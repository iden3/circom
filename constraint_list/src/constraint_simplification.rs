// Uncomment lines 163, 165, 336 and 338 to print cluster information
use super::{ConstraintStorage, EncodingIterator, SEncoded, Simplifier, A, C, S};
use crate::SignalMap;
use circom_algebra::num_bigint::BigInt;
use circom_algebra::modular_arithmetic;
use constraint_writers::json_writer::SubstitutionJSON;
use std::collections::{HashMap, HashSet, LinkedList, BTreeSet, VecDeque, BTreeMap};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use z3::ast::{Bool, Int};
use z3::{Config, Optimize, Solver, SatResult, with_z3_config};
use std::str::FromStr;
use std::fmt::Write as FmtWrite;
use std::fs;
use std::io::Write as IoWrite;
use bitwuzla_sys::*;
use std::ffi::CString;
use cadical::{Callbacks, Solver as CadicalSolver};

use std::time::Instant;

struct CadicalTimeout {
    started: Instant,
    timeout: f32,
    timed_out: Arc<AtomicBool>,
}

// Accumulated timeout for all the calls of the same cluster
impl CadicalTimeout {
    fn new(timeout_seconds: f32) -> Self {
        Self {
            started: Instant::now(),
            timeout: timeout_seconds,
            timed_out: Arc::new(AtomicBool::new(false)),
        }
    }

    fn new_with_state(timeout_seconds: f32, timed_out: Arc<AtomicBool>) -> Self {
        Self { started: Instant::now(), timeout: timeout_seconds, timed_out }
    }
}

impl Callbacks for CadicalTimeout {
    fn terminate(&mut self) -> bool {
        let timed_out = self.started.elapsed().as_secs_f32() >= self.timeout;
        if timed_out {
            self.timed_out.store(true, Ordering::Relaxed);
        }
        timed_out
    }
}

fn log_substitutions(substitutions: &LinkedList<S>, writer: &mut Option<SubstitutionJSON>) {
    use super::json_porting::port_substitution;
    if let Some(w) = writer {
        for s in substitutions {
            let (from, to) = port_substitution(s);
            w.write_substitution(&from, &to).unwrap();
        }
    }
}

#[derive(Default, Clone)]
struct Cluster {
    constraints: LinkedList<C>,
    num_signals: usize,
}
impl Cluster {
    pub fn new(constraint: C, num_signals: usize) -> Cluster {
        let mut new = Cluster::default();
        LinkedList::push_back(&mut new.constraints, constraint);
        new.num_signals = num_signals;
        new
    }

    pub fn merge(mut c0: Cluster, mut c1: Cluster) -> Cluster {
        let mut result = Cluster::default();
        LinkedList::append(&mut result.constraints, &mut c0.constraints);
        LinkedList::append(&mut result.constraints, &mut c1.constraints);
        result.num_signals = c0.num_signals + c1.num_signals - 1;
        result
    }

    pub fn size(&self) -> usize {
        LinkedList::len(&self.constraints)
    }
}

fn build_clusters(linear: LinkedList<C>, no_vars: usize) -> Vec<Cluster> {
    type ClusterArena = Vec<Option<Cluster>>;
    type ClusterPath = Vec<usize>;
    fn shrink_jumps_and_find(c_to_c: &mut ClusterPath, org: usize) -> usize {
        let mut current = org;
        let mut jumps = Vec::new();
        while current != c_to_c[current] {
            Vec::push(&mut jumps, current);
            current = c_to_c[current];
        }
        while let Some(redirect) = Vec::pop(&mut jumps) {
            c_to_c[redirect] = current;
        }
        current
    }

    fn arena_merge(arena: &mut ClusterArena, c_to_c: &mut ClusterPath, src: usize, dest: usize) {
        let current_dest = shrink_jumps_and_find(c_to_c, dest);
        let current_src = shrink_jumps_and_find(c_to_c, src);
        let c0 = std::mem::replace(&mut arena[current_dest], None).unwrap_or_default();
        let c1 = std::mem::replace(&mut arena[current_src], None).unwrap_or_default();
        let merged = Cluster::merge(c0, c1);
        arena[current_dest] = Some(merged);
        c_to_c[current_src] = current_dest;
    }

    let no_linear = LinkedList::len(&linear);
    let mut arena = ClusterArena::with_capacity(no_linear);
    let mut cluster_to_current = ClusterPath::with_capacity(no_linear);
    let mut signal_to_cluster = vec![no_linear; no_vars];
    for constraint in linear {
        if !constraint.is_empty() {
            let signals = C::take_cloned_signals(&constraint);
            let dest = ClusterArena::len(&arena);
            ClusterArena::push(&mut arena, Some(Cluster::new(constraint, signals.len())));
            Vec::push(&mut cluster_to_current, dest);
            for signal in signals {
                let prev = signal_to_cluster[signal];
                signal_to_cluster[signal] = dest;
                if prev < no_linear {
                    arena_merge(&mut arena, &mut cluster_to_current, prev, dest);
                }
            }
        }
    }
    let mut clusters = Vec::new();
    for cluster in arena {
        if let Some(cluster) = cluster {
            if Cluster::size(&cluster) != 0 {
                Vec::push(&mut clusters, cluster);
            }
        }
    }

    clusters
}

fn build_expr_clusters(
    expressions: &[(usize, BTreeMap<usize, BigInt>, usize)],
    field: &BigInt,
) -> Vec<Vec<usize>> {
    type ClusterPath = Vec<usize>;

    fn shrink_jumps_and_find(c_to_c: &mut ClusterPath, org: usize) -> usize {
        let mut current = org;
        let mut jumps = Vec::new();

        while current != c_to_c[current] {
            Vec::push(&mut jumps, current);
            current = c_to_c[current];
        }

        while let Some(redirect) = Vec::pop(&mut jumps) {
            c_to_c[redirect] = current;
        }

        current
    }

    fn arena_merge(c_to_c: &mut ClusterPath, src: usize, dest: usize) {
        let current_dest = shrink_jumps_and_find(c_to_c, dest);
        let current_src = shrink_jumps_and_find(c_to_c, src);

        c_to_c[current_src] = current_dest;
    }

    let no_expressions = expressions.len();
    let mut cluster_to_current: ClusterPath = (0..no_expressions).collect();
    let mut pair_to_expression: HashMap<(usize, usize, BigInt), usize> = HashMap::new();

    // let constant = C::constant_coefficient();
    // let zero = BigInt::from(0);

    for expression_id in 0..no_expressions {
        let (_, expr, _) = &expressions[expression_id];

        for (signal_a, signal_b, _, ratio) in get_expression_pairs(expr, field) {
            let pair = (signal_a, signal_b, ratio);

            if let Some(previous_expression) = pair_to_expression.get(&pair) {
                arena_merge(&mut cluster_to_current, *previous_expression, expression_id);
            } else {
                pair_to_expression.insert(pair, expression_id);
            }
        }

        // let terms: Vec<(usize, &BigInt)> = expr
        //     .iter()
        //     .filter(|(signal, coefficient)| **signal != constant && **coefficient != zero)
        //     .map(|(signal, coefficient)| (*signal, coefficient))
        //     .collect();

        // for i in 0..terms.len() {
        //     for j in i + 1..terms.len() {
        //         let (signal_a, coeff_a) = terms[i];
        //         let (signal_b, coeff_b) = terms[j];
        //         let ratio = match modular_arithmetic::div(coeff_b, coeff_a, field) {
        //             Ok(ratio) => ratio,
        //             Err(_) => continue,
        //         };
        //         let pair = (signal_a, signal_b, ratio);

        //         if let Some(previous_expression) = pair_to_expression.get(&pair) {
        //             arena_merge(&mut cluster_to_current, *previous_expression, expression_id);
        //         } else {
        //             pair_to_expression.insert(pair, expression_id);
        //         }
        //     }
        // }
    }

    let mut clusters: Vec<Vec<usize>> = Vec::new();

    for expression_id in 0..no_expressions {
        let root = shrink_jumps_and_find(&mut cluster_to_current, expression_id);

        while clusters.len() <= root {
            clusters.push(Vec::new());
        }

        clusters[root].push(expression_id);
    }

    clusters.retain(|cluster| !cluster.is_empty());

    clusters
}

fn inverse(values: &[&BigInt], field: &BigInt) -> Option<Vec<BigInt>> {
    let mut prefixes = Vec::with_capacity(values.len());
    let mut product = BigInt::from(1);
    for &value in values {
        prefixes.push(product.clone());
        product = modular_arithmetic::mul(&product, value, field);
    }

    let mut suffix_inverse = modular_arithmetic::div(&BigInt::from(1), &product, field).ok()?;
    let mut inverses = vec![BigInt::from(0); values.len()];
    for i in (0..values.len()).rev() {
        inverses[i] = modular_arithmetic::mul(&suffix_inverse, &prefixes[i], field);
        suffix_inverse = modular_arithmetic::mul(&suffix_inverse, values[i], field);
    }

    Some(inverses)
}

fn get_expression_pairs(
    expression: &BTreeMap<usize, BigInt>,
    field: &BigInt,
) -> Vec<(usize, usize, BigInt, BigInt)> {

    let zero = BigInt::from(0);
    let terms: Vec<(&usize, &BigInt)> = expression
        .iter()
        .filter(|(signal, coeff)| **signal != 0 && **coeff != zero)
        .collect();

    if terms.len() < 2 { return Vec::new(); }

    let coefficients: Vec<&BigInt> = terms.iter().map(|(_, coeff)| *coeff).collect();
    let inverses = match inverse(&coefficients, field) {
        Some(inverses) => inverses,
        None => return Vec::new(),
    };

    let mut pairs = Vec::with_capacity(terms.len() * (terms.len() - 1) / 2);

    for i in 0..terms.len() {
        for j in (i + 1)..terms.len() {
            // let signal_a = *terms[i].0;
            // let signal_b = *terms[j].0;

            // let coeff_a = terms[i].1;
            // let coeff_b = terms[j].1;

            // aux = signal_a + ratio * signal_b
            let ratio = modular_arithmetic::mul(terms[j].1, &inverses[i], field);
            pairs.push((*terms[i].0, *terms[j].0, BigInt::from(1), ratio));
            // if let Ok(ratio) = modular_arithmetic::div(coeff_b, coeff_a, field) {
            //     pairs.push((signal_a, signal_b, BigInt::from(1), ratio));
            // }
        }
    }

    pairs
}

fn count_variable_pairs(
    cluster: &[usize],
    expressions: &[(usize, BTreeMap<usize, BigInt>, usize)],
    field: &BigInt,
) -> (
    Vec<Vec<(usize, usize, BigInt, BigInt)>>,
    BTreeMap<(usize, usize, BigInt, BigInt), BTreeSet<usize>>,
    BTreeMap<usize, BTreeSet<(usize, usize, BigInt, BigInt)>>,
) {
    // (Vec<Vec<(usize, usize, BigInt, BigInt)>>, BTreeMap<(usize, usize, BigInt, BigInt), usize>, BTreeMap<usize, BTreeSet<(usize, usize, BigInt, BigInt)>>) {

    // let mut frequencies: BTreeMap<(usize, usize, BigInt, BigInt), usize> = BTreeMap::new();
    let mut occurrences: BTreeMap<(usize, usize, BigInt, BigInt), BTreeSet<usize>> =
        BTreeMap::new();
    let mut pairs_by_expression = vec![Vec::new(); expressions.len()];
    let mut pairs_by_frequency: BTreeMap<usize, BTreeSet<(usize, usize, BigInt, BigInt)>> =
        BTreeMap::new();

    for &expression_id in cluster {
        let (_, expression, _) = &expressions[expression_id];

        let pairs = get_expression_pairs(expression, field);

        for pair in &pairs {
            // *frequencies.entry(pair.clone()).or_insert(0) += 1;
            // add_pair_frequency(pair.clone(), &mut frequencies, &mut pairs_by_frequency);
            add_pair_frequency(
                pair.clone(),
                expression_id,
                &mut occurrences,
                &mut pairs_by_frequency,
            );
        }

        pairs_by_expression[expression_id] = pairs;
    }

    // (pairs_by_expression, frequencies, pairs_by_frequency)
    (pairs_by_expression, occurrences, pairs_by_frequency)
}

// fn add_pair_frequency(pair: (usize, usize, BigInt, BigInt), frequencies: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>, pairs_by_frequency: &mut BTreeMap<usize, BTreeSet<(usize, usize, BigInt, BigInt)>>) {
fn add_pair_frequency(
    pair: (usize, usize, BigInt, BigInt),
    expression_id: usize,
    occurrences: &mut BTreeMap<(usize, usize, BigInt, BigInt), BTreeSet<usize>>,
    pairs_by_frequency: &mut BTreeMap<usize, BTreeSet<(usize, usize, BigInt, BigInt)>>,
) {
    // let old_frequency = frequencies.get(&pair).copied().unwrap_or(0);
    let old_frequency = occurrences.get(&pair).map_or(0, |expression_ids| expression_ids.len());

    if old_frequency > 1 {
        if let Some(pairs) = pairs_by_frequency.get_mut(&old_frequency) {
            pairs.remove(&pair);

            if pairs.is_empty() {
                pairs_by_frequency.remove(&old_frequency);
            }
        }
    }

    // let new_frequency = old_frequency + 1;
    let expression_ids = occurrences.entry(pair.clone()).or_insert_with(BTreeSet::new);
    expression_ids.insert(expression_id);
    let new_frequency = expression_ids.len();

    // frequencies.insert(pair.clone(), new_frequency);
    if new_frequency > 1 {
        pairs_by_frequency.entry(new_frequency).or_insert_with(BTreeSet::new).insert(pair);
    }
}

// fn remove_pair_frequency(pair: &(usize, usize, BigInt, BigInt), frequencies: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>, pairs_by_frequency: &mut BTreeMap<usize, BTreeSet<(usize, usize, BigInt, BigInt)>>) {
//     let old_frequency = match frequencies.get(pair) {
//         Some(frequency) => *frequency,
//         None => return,
//     };
fn remove_pair_frequency(
    pair: &(usize, usize, BigInt, BigInt),
    expression_id: usize,
    occurrences: &mut BTreeMap<(usize, usize, BigInt, BigInt), BTreeSet<usize>>,
    pairs_by_frequency: &mut BTreeMap<usize, BTreeSet<(usize, usize, BigInt, BigInt)>>,
) {
    let expression_ids = match occurrences.get_mut(pair) {
        Some(expression_ids) => expression_ids,
        None => return,
    };

    let old_frequency = expression_ids.len();
    if !expression_ids.remove(&expression_id) {
        return;
    }

    let new_frequency = expression_ids.len();

    if old_frequency > 1 {
        if let Some(pairs) = pairs_by_frequency.get_mut(&old_frequency) {
            pairs.remove(pair);

            if pairs.is_empty() {
                pairs_by_frequency.remove(&old_frequency);
            }
        }
    }

    // if old_frequency == 1 {
    //     frequencies.remove(pair);
    // }
    if new_frequency == 0 {
        occurrences.remove(pair);
    } else if new_frequency > 1 {
        // let new_frequency = old_frequency - 1;

        // frequencies.insert(pair.clone(), new_frequency);
        pairs_by_frequency.entry(new_frequency).or_insert_with(BTreeSet::new).insert(pair.clone());
    }
}

fn select_most_frequent_pair(
    pairs_by_frequency: &BTreeMap<usize, BTreeSet<(usize, usize, BigInt, BigInt)>>,
) -> Option<((usize, usize, BigInt, BigInt), usize)> {
    let (&frequency, pairs) = pairs_by_frequency.iter().next_back()?;
    if frequency <= 1 {
        return None;
    }
    let pair = pairs.iter().next()?.clone();

    Some((pair, frequency))
}

fn select_any_occurrence_pair(
    occurrences: &BTreeMap<(usize, usize, BigInt, BigInt), BTreeSet<usize>>,
) -> Option<((usize, usize, BigInt, BigInt), usize)> {
    let (pair, expression_ids) = occurrences.iter().next()?;
    let expression_id = expression_ids.iter().next()?;
    Some((pair.clone(), *expression_id))
}

fn create_aux_constraint(
    auxiliary: usize,
    pair: &(usize, usize, BigInt, BigInt),
    field: &BigInt,
) -> C {
    let mut coefficients = BTreeMap::new();

    coefficients.insert(0, BigInt::from(0));
    coefficients.insert(pair.0, pair.2.clone());
    coefficients.insert(pair.1, pair.3.clone());

    let coefficients: HashMap<usize, BigInt> = coefficients.into_iter().collect();

    let substitution = S::new(auxiliary, A::Linear { coefficients }).unwrap();

    S::substitution_into_constraint(substitution, field)
}

fn apply_pair_to_cluster(
    storage: &mut ConstraintStorage,
    cluster: &[usize],
    expressions: &[(usize, BTreeMap<usize, BigInt>, usize)],
    pair: (usize, usize, BigInt, BigInt),
    aux_signals: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>,
    next_aux: &mut usize,
    non_linear_map: &mut SignalToConstraints,
    field: &BigInt,
) -> (usize, Vec<usize>) {
    // let aux = aux_signals.get(&pair).copied().unwrap_or(*next_aux);
    let existing_aux = aux_signals.get(&pair).copied();
    let aux = existing_aux.unwrap_or(*next_aux);

    let (signal_a, signal_b, coeff_a, coeff_b) = (&pair.0, &pair.1, &pair.2, &pair.3);
    let mut previous_constraint = None;
    // let mut modified_constraints = Vec::new();
    // let mut modified_ids = Vec::new();
    let mut modified_constraints = Vec::with_capacity(cluster.len());
    let mut modified_ids = Vec::with_capacity(cluster.len());

    for &expression_id in cluster {
        let (constraint_id, _, _) = &expressions[expression_id];

        if previous_constraint == Some(*constraint_id) {
            continue;
        }

        previous_constraint = Some(*constraint_id);

        let mut constraint = storage.read_constraint(*constraint_id).unwrap();
        if constraint
            .replace_pair_with_auxiliary(*signal_a, coeff_a, *signal_b, coeff_b, aux, field)
        {
            modified_constraints.push((*constraint_id, constraint));
            modified_ids.push(*constraint_id);
        }
    }

    if modified_constraints.is_empty() {
        return (aux, modified_ids);
    }

    // if !aux_signals.contains_key(&pair) {
    if existing_aux.is_none() {
        let constraint = create_aux_constraint(aux, &pair, field);
        let constraint_id = storage.add_constraint(constraint);
        non_linear_map.entry(aux).or_insert_with(LinkedList::new).push_back(constraint_id);
        aux_signals.insert(pair, aux);
        *next_aux += 1;
    }

    for (constraint_id, mut constraint) in modified_constraints {
        constraint.normalize_constraint(field);
        storage.replace(constraint_id, constraint);
    }

    (aux, modified_ids)
}

fn apply_pair_to_staged_cluster(
    constraints: &mut BTreeMap<usize, C>,
    cluster: &[usize],
    expressions: &[(usize, BTreeMap<usize, BigInt>, usize)],
    pair: &(usize, usize, BigInt, BigInt),
    auxiliary: usize,
    field: &BigInt,
) -> Vec<usize> {
    let mut processed_constraints = BTreeSet::new();
    let mut modified_ids = Vec::new();

    for &expression_id in cluster {
        let constraint_id = expressions[expression_id].0;
        if !processed_constraints.insert(constraint_id) {
            continue;
        }

        let constraint =
            constraints.get_mut(&constraint_id).expect("staged cluster constraint must exist");
        if constraint
            .replace_pair_with_auxiliary(pair.0, &pair.2, pair.1, &pair.3, auxiliary, field)
        {
            constraint.normalize_constraint(field);
            modified_ids.push(constraint_id);
        }
    }

    modified_ids
}

fn restore_plonk_constraints(
    storage: &mut ConstraintStorage,
    aux_signals: &BTreeMap<(usize, usize, BigInt, BigInt), usize>,
    auxiliary_constraint_ids: &BTreeMap<usize, usize>,
    non_linear_map: &mut SignalToConstraints,
    deleted: &mut HashSet<usize>,
    field: &BigInt,
) {
    let mut substitutions = Vec::with_capacity(aux_signals.len());
    // let mut auxiliary_sources: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut auxiliary_sources: HashMap<usize, Vec<usize>> = HashMap::with_capacity(aux_signals.len());
    for (pair, auxiliary) in aux_signals {
        let mut coefficients = BTreeMap::new();
        coefficients.insert(C::constant_coefficient(), BigInt::from(0));
        coefficients.insert(pair.0, pair.2.clone());
        coefficients.insert(pair.1, pair.3.clone());
        let coefficients: HashMap<usize, BigInt> = coefficients.into_iter().collect();
        substitutions.push((*auxiliary, S::new(*auxiliary, A::Linear { coefficients }).unwrap()));
        auxiliary_sources.insert(*auxiliary, vec![pair.0, pair.1]);
    }
    let substitutions: HashMap<usize, S> = substitutions.into_iter().collect();

    let definition_ids: BTreeSet<usize> = auxiliary_constraint_ids.values().cloned().collect();
    let constraint_ids = storage.get_ids();

    for constraint_id in constraint_ids.iter().copied() {
        if !definition_ids.contains(&constraint_id) {
            let mut constraint = storage.read_constraint(constraint_id).unwrap();
            let mut changed = true;
            // Repeats while the constraint is plonk after substituying
            while changed {
                changed = false;
                let mut limit = usize::MAX;

                while let Some(auxiliary) = constraint
                    .a()
                    .keys()
                    .chain(constraint.b().keys())
                    .chain(constraint.c().keys())
                    .copied()
                    .filter(|signal| *signal < limit && substitutions.contains_key(signal))
                    .max()
                {
                    limit = auxiliary;
                    let mut candidate = constraint.clone();
                    C::apply_substitution(&mut candidate, &substitutions[&auxiliary], field);
                    if candidate.is_plonk() {
                        constraint = candidate;
                        changed = true;
                    }
                }

                // for (auxiliary, substitution) in &substitutions {
                //     if !constraint.a().contains_key(auxiliary)
                //         && !constraint.b().contains_key(auxiliary)
                //         && !constraint.c().contains_key(auxiliary)
                //     {
                //         continue;
                //     }

                //     let mut candidate = constraint.clone();
                //     C::apply_substitution(&mut candidate, substitution, field);
                //     // candidate.normalize_constraint(field);
                //     if candidate.is_plonk() {
                //         constraint = candidate;
                //         changed = true;
                //     }
                // }
            }
            storage.replace(constraint_id, constraint);
        }
    }

    // Checks which variables are not necessary and deletes them
    // let mut used_auxiliaries = BTreeSet::new();
    let mut used_auxiliaries = HashSet::with_capacity(auxiliary_sources.len());
    // let mut pending = Vec::new();
    let mut pending = Vec::with_capacity(auxiliary_sources.len());
    for constraint_id in constraint_ids.iter().copied() {
        if definition_ids.contains(&constraint_id) {
            continue;
        }
        let constraint = storage.read_constraint(constraint_id).unwrap();
        for signal in C::take_cloned_signals(&constraint) {
            if auxiliary_sources.contains_key(&signal) {
                pending.push(signal);
            }
        }
    }

    // while let Some(auxiliary) = pending.pop() {
    //     if !used_auxiliaries.insert(auxiliary) {
    //         continue;
    //     }
    //     if let Some(sources) = auxiliary_sources.get(&auxiliary) {
    //         for source in sources {
    //             if auxiliary_sources.contains_key(source) {
    //                 pending.push(*source);
    //             }
    //         }
    //     }
    // }

    while let Some(auxiliary) = pending.pop() {
        if !used_auxiliaries.insert(auxiliary) {
            continue;
        }

        if let Some(sources) = auxiliary_sources.get(&auxiliary) {
            for &source in sources {
                if auxiliary_sources.get(&source).is_some() {
                    pending.push(source);
                }
            }
        }
    }

    for (auxiliary, constraint_id) in auxiliary_constraint_ids {
        if !used_auxiliaries.contains(auxiliary) {
            storage.replace(*constraint_id, C::empty());
            non_linear_map.remove(auxiliary);
            deleted.insert(*auxiliary);
        }
    }
    let _removed = storage.extract_with(&|constraint| C::is_empty(constraint));
}

// Optimization of the number of new variables introduced, using an SMT solver
// fn variables_optimization(
//     storage: &mut ConstraintStorage,
//     expression: &[(usize, BTreeMap<usize, BigInt>, usize)],
//     cluster: &[usize],
//     aux_signals: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>,
//     next_aux: &mut usize,
//     non_linear_map: &mut SignalToConstraints,
//     field: &BigInt,
// ) {
//     let mut constraints_ids = Vec::new();
//     let mut coeffs_and_vars: Vec<(usize, BigInt)> = Vec::new();

//     for &expression_id in cluster {
//         let constraint_id = expression[expression_id].0;
//         if !constraints_ids.contains(&constraint_id) {
//             constraints_ids.push(constraint_id);
//         }

//         for (var, coeff) in &expression[expression_id].1 {
//             if *var == 0 || coeff == &BigInt::from(0) {
//                 continue;
//             }

//             let pair = (*var, coeff.clone());
//             if !coeffs_and_vars.contains(&pair) {
//                 coeffs_and_vars.push(pair);
//             }
//         }
//     }

//     let mut vars_per_expression: Vec<Vec<bool>> = Vec::new();

//     for &expression_id in cluster {
//         let expression_coeffs = &expression[expression_id].1;
//         let mut v = Vec::new();

//         for (var, coeff) in &coeffs_and_vars {
//             let present = expression_coeffs.get(var) == Some(coeff);
//             v.push(present);
//         }

//         vars_per_expression.push(v);
//     }

//     let mut bound = cluster.len(); // Maximum number of variables that are needed to transform all the expressions of the cluster into plonk
//     for &expression_id in cluster {
//         bound += expression[expression_id].2;
//     }

//     let config = Config::new();
//     with_z3_config(&config, || {
//         let mut solver = Solver::new();
//         let zero = Int::from_i64(0);
//         let one = Int::from_i64(1);

//         let mut expr_use_vars = Vec::new();
//         let rows_expr = cluster.len();
//         // Because we are impossing that each expression at the end just has 1 variable, it cannot be an original expression because if not, it will plonk originally
//         let cols_expr = bound;

//         for e in 0..rows_expr {
//             for c in 0..cols_expr {
//                 let var = Bool::new_const(format!("expr_{}_uses_var_{}", e, c));

//                 expr_use_vars.push(var);
//             }
//         }

//         let get_expr_uses = |r: usize, c: usize| expr_use_vars[r * cols_expr + c].clone();

//         let mut vars_composition = Vec::new();
//         let rows_vars = bound;
//         let cols_vars = coeffs_and_vars.len() + bound;

//         for v in 0..rows_vars {
//             for c in 0..cols_vars {
//                 let v = Bool::new_const(format!("var_{}_uses_{}", v, c));
//                 vars_composition.push(v);
//             }
//         }

//         let get_v_composition = |r: usize, c: usize| vars_composition[r * cols_vars + c].clone();

//         // Each new variable can be empty or formed with exactly 2 original variables or previous declared new variables
//         for v in 0..rows_vars {
//             // At most 2 positions are used for each variable
//             for c in 0..cols_vars {
//                 let c_used = get_v_composition(v, c);
//                 for c_next in c + 1..cols_vars {
//                     let both_used = Bool::and(&[&get_v_composition(v, c_next), &c_used]);
//                     for c_not in c_next + 1..cols_vars {
//                         let c_not_used = get_v_composition(v, c_not);

//                         // If both variables are used yet, any other variable can be used
//                         solver.assert(Bool::or(&[&both_used.not(), &c_not_used.not()]));
//                     }
//                 }
//             }

//             // At least 2 positions or 0 are used for each variable
//             let mut is_empty = Bool::from_bool(true);
//             for c in 0..cols_vars {
//                 is_empty = Bool::and(&[&is_empty, &&get_v_composition(v, c).not()]);
//             }

//             for c in 0..cols_vars {
//                 let current = get_v_composition(v, c);
//                 let mut another_used = Bool::from_bool(false);

//                 for other_c in 0..cols_vars {
//                     if other_c != c {
//                         another_used = Bool::or(&[&another_used, &get_v_composition(v, other_c)]);
//                     }
//                 }

//                 solver.assert(Bool::or(&[&is_empty, &current.not(), &another_used]));
//             }

//             // If a variable is not empty it is because it is used by someone.
//             let mut used_by_another_var = Bool::from_bool(false);
//             for next_var in (v + 1)..rows_vars {
//                 let uses_v = get_v_composition(next_var, coeffs_and_vars.len() + v);
//                 used_by_another_var = Bool::or(&[&used_by_another_var, &uses_v]);
//             }

//             let mut used_by_final_expr = Bool::from_bool(false);
//             for e in 0..rows_expr {
//                 let uses_v = get_expr_uses(e, v);
//                 used_by_final_expr = Bool::or(&[&used_by_final_expr, &uses_v]);
//             }

//             solver.assert(Bool::or(&[
//                 &is_empty,
//                 &Bool::or(&[&used_by_another_var, &used_by_final_expr]),
//             ]));

//             // Cannot exist two variables with the same composition except for the empty variables
//             for next in (v + 1)..rows_vars {
//                 let mut different = Bool::from_bool(false);
//                 for c in 0..cols_vars {
//                     let comp_v = get_v_composition(v, c);
//                     let comp_next = get_v_composition(next, c);
//                     different = Bool::or(&[&different, &comp_v._eq(&comp_next).not()]);
//                 }
//                 solver.assert(Bool::or(&[&is_empty, &different]));
//             }

//             // If a variable uses another variable created before, then the next variables must hold the same. First appear the variables that only use factors
//             let mut uses_another_var = Bool::from_bool(false);
//             for c in (coeffs_and_vars.len())..v {
//                 let comp_v = get_v_composition(v, c);
//                 uses_another_var = Bool::or(&[&uses_another_var, &comp_v]);
//             }

//             for next in (v + 1)..rows_vars {
//                 let mut next_var_uses_another_var = Bool::from_bool(false);
//                 let mut next_is_empty = Bool::from_bool(true);
//                 for c in coeffs_and_vars.len()..next {
//                     // because it can only use previous vars ..cols_vars
//                     let comp_next = get_v_composition(next, c);
//                     next_var_uses_another_var = Bool::or(&[&next_var_uses_another_var, &comp_next]);
//                     next_is_empty = Bool::and(&[&next_is_empty, &comp_next.not()]);
//                 }
//                 solver.assert(Bool::or(&[
//                     &uses_another_var.not(),
//                     &next_is_empty,
//                     &next_var_uses_another_var,
//                 ]));
//             }

//             let empty: Vec<Bool> = (0..rows_vars)
//                 .map(|v| {
//                     let nots: Vec<Bool> =
//                         (0..cols_vars).map(|c| get_v_composition(v, c).not()).collect();
//                     Bool::and(&nots.iter().collect::<Vec<_>>())
//                 })
//                 .collect();

//             // Ordered by its maximum column
//             for var in 0..rows_vars.saturating_sub(1) {
//                 for c in 0..cols_vars {
//                     let mut lits: Vec<Bool> =
//                         (c..cols_vars).map(|k| get_v_composition(var + 1, k)).collect();
//                     lits.push(empty[var + 1].clone());
//                     solver.assert(
//                         &get_v_composition(var, c)
//                             .implies(&Bool::or(&lits.iter().collect::<Vec<_>>())),
//                     );
//                 }
//             }

//             // Two terms with the same variables cannot be used in the same variable
//             for first in 0..coeffs_and_vars.len() {
//                 for second in (first + 1)..coeffs_and_vars.len() {
//                     if coeffs_and_vars[first].0 == coeffs_and_vars[second].0 {
//                         solver.assert(Bool::or(&[
//                             &get_v_composition(v, first).not(),
//                             &get_v_composition(v, second).not(),
//                         ]));
//                     }
//                 }
//             }
//         }

//         // Each new variable can only use previous variables and cannot use itself to create a new variable
//         for v in 0..rows_vars {
//             for c in (coeffs_and_vars.len() + v)..cols_vars {
//                 solver.assert(&get_v_composition(v, c).not());
//             }
//         }

//         // Empty variables must be at the end of the matrix
//         for v in 0..rows_vars.saturating_sub(1) {
//             let mut empty_var = Bool::from_bool(true);
//             let mut empty_next = Bool::from_bool(true);

//             for c in 0..cols_vars {
//                 let selected_v = get_v_composition(v, c);
//                 empty_var = Bool::and(&[&empty_var, &selected_v.not()]);

//                 let selected_next = get_v_composition(v + 1, c);
//                 empty_next = Bool::and(&[&empty_next, &selected_next.not()]);
//             }

//             solver.assert(Bool::or(&[&empty_var.not(), &empty_next]));
//         }

//         // We must check that every subexpression contained in the original expression, is also contained in the transformed one
//         // Does each new variable contain or not a subexpression: just itself or another variable that is contained on it
//         let mut subexpressions_var: Vec<Vec<Bool>> = Vec::new();
//         for v in 0..rows_vars {
//             let mut sub_vars: Vec<Bool> = Vec::new();
//             for subexpr in 0..coeffs_and_vars.len() {
//                 let mut contains_subexpr = get_v_composition(v, subexpr);

//                 for prev_v in 0..v {
//                     let uses_prev = get_v_composition(v, coeffs_and_vars.len() + prev_v);

//                     let prev_contains = &subexpressions_var[prev_v][subexpr];
//                     let uses_subexpr_through_prev = Bool::and(&[&uses_prev, prev_contains]);

//                     contains_subexpr = Bool::or(&[&contains_subexpr, &uses_subexpr_through_prev]);
//                 }
//                 sub_vars.push(contains_subexpr);
//             }
//             subexpressions_var.push(sub_vars);
//         }

//         for e in 0..rows_expr {
//             for subexpr in 0..coeffs_and_vars.len() {
//                 let mut used = Bool::from_bool(false);

//                 for v in 0..rows_vars {
//                     used = Bool::or(&[
//                         &used,
//                         &Bool::and(&[&get_expr_uses(e, v), &subexpressions_var[v][subexpr]]),
//                     ]);
//                 }

//                 // If the initial expression contains this subexpression, it must be used by the transformed expression directly or by a variable that it uses
//                 if vars_per_expression[e][subexpr] {
//                     solver.assert(used);
//                 }
//                 // Otherwise it must not be used by the transformed expression or any variable that it uses
//                 else {
//                     solver.assert(used.not());
//                 }
//             }
//         }

//         // Substituted by: each expression at the end just has 1 variable. If it uses one variable, it cannot use any of the following variables
//         for e in 0..rows_expr {
//             for c in 0..cols_expr {
//                 let used = get_expr_uses(e, c);

//                 for next in c + 1..cols_expr {
//                     solver.assert(Bool::or(&[&used.not(), &get_expr_uses(e, next).not()]));
//                 }
//             }
//         }

//         // An expression just uses non empty variables
//         for e in 0..rows_expr {
//             for v in 0..rows_vars {
//                 let mut empty_var = Bool::from_bool(true);

//                 for c in 0..cols_vars {
//                     let selected = get_v_composition(v, c);
//                     empty_var = Bool::and(&[&empty_var, &selected.not()]);
//                 }

//                 let expr_uses_aux = get_expr_uses(e, v);

//                 // Or it does not use it, or if it uses is because the variable is not empty
//                 solver.assert(Bool::or(&[&expr_uses_aux.not(), &empty_var.not()]));
//             }
//         }

//         match solver.check() {
//             SatResult::Sat => {
//                 let mut model = solver.get_model().expect("SAT result must have a model");
//                 let mut created_variables = (0..rows_vars)
//                     .filter(|v| {
//                         (0..cols_vars).any(|c| {
//                             model
//                                 .eval(&vars_composition[v * cols_vars + c], true)
//                                 .and_then(|value| value.as_bool())
//                                 .unwrap_or(false)
//                         })
//                     })
//                     .count();
//                 println!("\nSolution found with {} variables", created_variables);

//                 // Active variables form a prefix, so disabling the last one tests whether
//                 // the same constraints can be represented with fewer auxiliaries --> Incremental solving
//                 loop {
//                     if created_variables == 0 {
//                         break;
//                     }
//                     for col in 0..cols_vars {
//                         solver.assert(&get_v_composition(created_variables - 1, col).not());
//                     }

//                     for e in 0..rows_expr {
//                         solver.assert(&get_expr_uses(e, created_variables - 1).not());
//                     }

//                     match solver.check() {
//                         SatResult::Sat => {
//                             model = solver.get_model().expect("SAT result must have a model");
//                             created_variables = (0..rows_vars)
//                                 .filter(|v| {
//                                     (0..cols_vars).any(|c| {
//                                         model
//                                             .eval(&vars_composition[v * cols_vars + c], true)
//                                             .and_then(|value| value.as_bool())
//                                             .unwrap_or(false)
//                                     })
//                                 })
//                                 .count();
//                             println!("\nSolution found with {} variables", created_variables);
//                         }
//                         SatResult::Unsat => break,
//                         SatResult::Unknown => {
//                             println!(
//                                 "\nVariable minimization: UNKNOWN; keeping the last SAT solution"
//                             );
//                             break;
//                         }
//                     }
//                 }

//                 println!("\nFinal solution found with {} variables", created_variables);

//                 let is_selected = |variable: &Bool| {
//                     model.eval(variable, true).and_then(|value| value.as_bool()).unwrap_or(false)
//                 };

//                 let mut model_aux_signals = vec![None; rows_vars];
//                 for v in 0..created_variables {
//                     let selected_sources: Vec<usize> = (0..cols_vars)
//                         .filter(|c| is_selected(&vars_composition[v * cols_vars + c]))
//                         .collect();
//                     if selected_sources.is_empty() {
//                         continue;
//                     }

//                     let source = |column: usize, model_aux_signals: &[Option<usize>]| {
//                         if column < coeffs_and_vars.len() {
//                             (coeffs_and_vars[column].0, coeffs_and_vars[column].1.clone())
//                         } else {
//                             let previous_aux = column - coeffs_and_vars.len();
//                             (model_aux_signals[previous_aux].unwrap(), BigInt::from(1))
//                         }
//                     };
//                     let (signal_a, coeff_a) = source(selected_sources[0], &model_aux_signals);
//                     let (signal_b, coeff_b) = source(selected_sources[1], &model_aux_signals);
//                     let pair = (signal_a, signal_b, coeff_a, coeff_b);
//                     let auxiliary = apply_pair_to_cluster(
//                         storage,
//                         cluster,
//                         expression,
//                         pair,
//                         aux_signals,
//                         next_aux,
//                         non_linear_map,
//                         field,
//                     );
//                     model_aux_signals[v] = Some(auxiliary);
//                 }

//                 if created_variables > 0 {
//                     println!("New constraints:");
//                     let mut introduced = 0;
//                     for v in 0..created_variables {
//                         let mut terms = Vec::new();
//                         for c in 0..cols_vars {
//                             if !is_selected(&vars_composition[v * cols_vars + c]) {
//                                 continue;
//                             }

//                             if c < coeffs_and_vars.len() {
//                                 let (signal, coefficient) = &coeffs_and_vars[c];
//                                 terms.push(format!("{} * x{}", coefficient, signal));
//                             } else {
//                                 let previous_aux = c - coeffs_and_vars.len();
//                                 terms
//                                     .push(format!("x{}", model_aux_signals[previous_aux].unwrap()));
//                             }
//                         }

//                         if !terms.is_empty() {
//                             let auxiliary = model_aux_signals[v].unwrap();
//                             println!("  x{} = {}", auxiliary, terms.join(" + "));
//                             introduced += 1;
//                         }
//                     }

//                     println!("Introduced variables ({}):", introduced);
//                     for v in 0..created_variables {
//                         println!("  x{}", model_aux_signals[v].unwrap());
//                     }

//                     println!("Transformed expressions:");
//                     for e in 0..rows_expr {
//                         let expression_id = cluster[e];
//                         let mut terms = Vec::new();
//                         if let Some(constant) = expression[expression_id].1.get(&0) {
//                             if constant != &BigInt::from(0) {
//                                 terms.push(constant.to_string());
//                             }
//                         }

//                         for v in 0..created_variables {
//                             if is_selected(&expr_use_vars[e * cols_expr + v]) {
//                                 terms.push(format!("x{}", model_aux_signals[v].unwrap()));
//                             }
//                         }

//                         println!("  expression {}: {}", expression_id, terms.join(" + "));
//                     }
//                 }
//             }
//             SatResult::Unsat => {
//                 println!("\nVariable optimization: UNSAT");
//             }
//             SatResult::Unknown => {
//                 println!("\nVariable optimization: UNKNOWN");
//             }
//         }
//     })
// }

// fn variables_optimization_unsat_core(
//     storage: &mut ConstraintStorage,
//     expression: &[(usize, BTreeMap<usize, BigInt>, usize)],
//     cluster: &[usize],
//     aux_signals: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>,
//     next_aux: &mut usize,
//     non_linear_map: &mut SignalToConstraints,
//     field: &BigInt,
//     cluster_id: usize,
//     auxiliary_constraint_ids: &mut BTreeMap<usize, usize>,
// ) {
//     let mut constraints_ids = Vec::new();
//     let mut coeffs_and_vars: Vec<(usize, BigInt)> = Vec::new();

//     for &expression_id in cluster {
//         let constraint_id = expression[expression_id].0;
//         if !constraints_ids.contains(&constraint_id) {
//             constraints_ids.push(constraint_id);
//         }

//         for (var, coeff) in &expression[expression_id].1 {
//             if *var == 0 || coeff == &BigInt::from(0) {
//                 continue;
//             }

//             let pair = (*var, coeff.clone());
//             if !coeffs_and_vars.contains(&pair) {
//                 coeffs_and_vars.push(pair);
//             }
//         }
//     }

//     let mut vars_per_expression: Vec<Vec<bool>> = Vec::new();

//     for &expression_id in cluster {
//         let expression_coeffs = &expression[expression_id].1;
//         let mut v = Vec::new();

//         for (var, coeff) in &coeffs_and_vars {
//             let present = expression_coeffs.get(var) == Some(coeff);
//             v.push(present);
//         }

//         vars_per_expression.push(v);
//     }

//     let mut bound = cluster.len(); // Maximum number of variables that are needed to transform all the expressions of the cluster into plonk
//     for &expression_id in cluster {
//         bound += expression[expression_id].2;
//     }

//     let config = Config::new();

//     // Unsatisfiable core
//     let mut tracked_assertions: Vec<(String, String)> = Vec::new();
//     let mut assertion_id = 0usize;

//     macro_rules! assert_tracked {
//         ($solver:expr, $constraint:expr, $description:expr) => {{
//             let tracking_name = format!("track_{}", assertion_id);
//             let tracking = Bool::new_const(tracking_name.as_str());

//             $solver.assert_and_track($constraint, &tracking);

//             tracked_assertions.push((tracking_name, $description.to_string()));

//             assertion_id += 1;
//         }};
//     }

//     with_z3_config(&config, || {
//         let mut solver = Solver::new();
//         let zero = Int::from_i64(0);
//         let one = Int::from_i64(1);

//         let mut expr_use_vars = Vec::new();
//         let rows_expr = cluster.len();
//         // Because we are impossing that each expression at the end just has 1 variable, it cannot be an original expression because if not, it will plonk originally
//         let cols_expr = bound;

//         for e in 0..rows_expr {
//             for c in 0..cols_expr {
//                 let var = Bool::new_const(format!("expr_{}_uses_var_{}", e, c));

//                 expr_use_vars.push(var);
//             }
//         }

//         let get_expr_uses = |r: usize, c: usize| expr_use_vars[r * cols_expr + c].clone();

//         let mut vars_composition = Vec::new();
//         let rows_vars = bound;
//         let cols_vars = coeffs_and_vars.len() + bound;

//         for v in 0..rows_vars {
//             for c in 0..cols_vars {
//                 let v = Bool::new_const(format!("var_{}_uses_{}", v, c));
//                 vars_composition.push(v);
//             }
//         }

//         let get_v_composition = |r: usize, c: usize| vars_composition[r * cols_vars + c].clone();

//         // Each new variable can be empty or formed with exactly 2 original variables or previous declared new variables
//         for v in 0..rows_vars {
//             // At most 2 positions are used for each variable
//             for c in 0..cols_vars {
//                 let c_used = get_v_composition(v, c);
//                 for c_next in c + 1..cols_vars {
//                     let both_used = Bool::and(&[&get_v_composition(v, c_next), &c_used]);
//                     for c_not in c_next + 1..cols_vars {
//                         let c_not_used = get_v_composition(v, c_not);

//                         // If both variables are used yet, any other variable can be used
//                         assert_tracked!(
//                             solver,
//                             Bool::or(&[&both_used.not(), &c_not_used.not()]),
//                             format!("Variable composition at most 2: v{} c{} c_not{}", v, c, c_not)
//                         );
//                     }
//                 }
//             }

//             // At least 2 positions or 0 are used for each variable because it can always be rebuild with 2 elements per variable because if not the expression would be plonk initially (1 variable)
//             let mut is_empty = Bool::from_bool(true);
//             for c in 0..cols_vars {
//                 is_empty = Bool::and(&[&is_empty, &&get_v_composition(v, c).not()]);
//             }

//             for c in 0..cols_vars {
//                 let current = get_v_composition(v, c);
//                 let mut another_used = Bool::from_bool(false);

//                 for other_c in 0..cols_vars {
//                     if other_c != c {
//                         another_used = Bool::or(&[&another_used, &get_v_composition(v, other_c)]);
//                     }
//                 }

//                 assert_tracked!(
//                     solver,
//                     Bool::or(&[&is_empty, &current.not(), &another_used]),
//                     format!("Variable composition at least 2: v{} c{}", v, c)
//                 );
//             }

//             // If a variable is not empty it is because it is used by someone.
//             let mut used_by_another_var = Bool::from_bool(false);
//             for next_var in (v + 1)..rows_vars {
//                 let uses_v = get_v_composition(next_var, coeffs_and_vars.len() + v);
//                 used_by_another_var = Bool::or(&[&used_by_another_var, &uses_v]);
//             }

//             let mut used_by_final_expr = Bool::from_bool(false);
//             for e in 0..rows_expr {
//                 let uses_v = get_expr_uses(e, v);
//                 used_by_final_expr = Bool::or(&[&used_by_final_expr, &uses_v]);
//             }

//             assert_tracked!(
//                 solver,
//                 Bool::or(&[&is_empty, &Bool::or(&[&used_by_another_var, &used_by_final_expr])]),
//                 format!("Used by someone or empty: v{}", v)
//             );

//             // Cannot exist two variables with the same composition except for the empty variables
//             for next in (v + 1)..rows_vars {
//                 let mut different = Bool::from_bool(false);
//                 for c in 0..cols_vars {
//                     let comp_v = get_v_composition(v, c);
//                     let comp_next = get_v_composition(next, c);
//                     different = Bool::or(&[&different, &comp_v._eq(&comp_next).not()]);
//                 }
//                 assert_tracked!(
//                     solver,
//                     Bool::or(&[&is_empty, &different]),
//                     format!("Two vars same composition: v{} next{}", v, next)
//                 );
//             }

//             // If a variable uses another variable created before, then the next variables must hold the same. First appear the variables that only use factors
//             let mut uses_another_var = Bool::from_bool(false);
//             for c in (coeffs_and_vars.len())..v {
//                 let comp_v = get_v_composition(v, c);
//                 uses_another_var = Bool::or(&[&uses_another_var, &comp_v]);
//             }

//             for next in (v + 1)..rows_vars {
//                 let mut next_var_uses_another_var = Bool::from_bool(false);
//                 let mut next_is_empty = Bool::from_bool(true);
//                 for c in coeffs_and_vars.len()..next {
//                     // because it can only use previous
//                     let comp_next = get_v_composition(next, c);
//                     next_var_uses_another_var = Bool::or(&[&next_var_uses_another_var, &comp_next]);
//                     next_is_empty = Bool::and(&[&next_is_empty, &comp_next.not()]);
//                 }
//                 assert_tracked!(
//                     solver,
//                     Bool::or(&[
//                         &uses_another_var.not(),
//                         &next_is_empty,
//                         &next_var_uses_another_var
//                     ]),
//                     format!("First variables with only factors: v{} next{}", v, next)
//                 );
//             }

//             // Two terms with the same variables cannot be used in the same variable
//             for first in 0..coeffs_and_vars.len() {
//                 for second in (first + 1)..coeffs_and_vars.len() {
//                     if coeffs_and_vars[first].0 == coeffs_and_vars[second].0 {
//                         assert_tracked!(
//                             solver,
//                             Bool::or(&[
//                                 &get_v_composition(v, first).not(),
//                                 &get_v_composition(v, second).not()
//                             ]),
//                             format!(
//                                 "Two terms with same variables: v{} first{} second{}",
//                                 v, first, second
//                             )
//                         );
//                     }
//                 }
//             }
//         }

//         let empty: Vec<Bool> = (0..rows_vars)
//             .map(|v| {
//                 let nots: Vec<Bool> =
//                     (0..cols_vars).map(|c| get_v_composition(v, c).not()).collect();
//                 Bool::and(&nots.iter().collect::<Vec<_>>())
//             })
//             .collect();

//         // Ordered by its maximum column
//         for var in 0..rows_vars.saturating_sub(1) {
//             for c in 0..cols_vars {
//                 let mut lits: Vec<Bool> =
//                     (c..cols_vars).map(|k| get_v_composition(var + 1, k)).collect();
//                 lits.push(empty[var + 1].clone());
//                 assert_tracked!(
//                     solver,
//                     &get_v_composition(var, c).implies(&Bool::or(&lits.iter().collect::<Vec<_>>())),
//                     format!("Order column var{} c{}", var, c)
//                 );
//             }
//         }

//         // Each new variable can only use previous variables and cannot use itself to create a new variable
//         for v in 0..rows_vars {
//             for c in (coeffs_and_vars.len() + v)..cols_vars {
//                 assert_tracked!(
//                     solver,
//                     &get_v_composition(v, c).not(),
//                     format!("Only use previous vars: v{} c{}", v, c)
//                 );
//             }
//         }

//         // Empty variables must be at the end of the matrix
//         for v in 0..rows_vars.saturating_sub(1) {
//             let mut empty_var = Bool::from_bool(true);
//             let mut empty_next = Bool::from_bool(true);

//             for c in 0..cols_vars {
//                 let selected_v = get_v_composition(v, c);
//                 empty_var = Bool::and(&[&empty_var, &selected_v.not()]);

//                 let selected_next = get_v_composition(v + 1, c);
//                 empty_next = Bool::and(&[&empty_next, &selected_next.not()]);
//             }

//             assert_tracked!(
//                 solver,
//                 Bool::or(&[&empty_var.not(), &empty_next]),
//                 format!("Empty vars at the end: v{}", v)
//             );
//         }

//         // We must check that every subexpression contained in the original expression, is also contained in the transformed one
//         // Does each new variable contain or not a subexpression: just itself or another variable that is contained on it
//         let mut subexpressions_var: Vec<Vec<Bool>> = Vec::new();
//         for v in 0..rows_vars {
//             let mut sub_vars: Vec<Bool> = Vec::new();
//             for subexpr in 0..coeffs_and_vars.len() {
//                 let mut contains_subexpr = get_v_composition(v, subexpr);

//                 for prev_v in 0..v {
//                     let uses_prev = get_v_composition(v, coeffs_and_vars.len() + prev_v);

//                     let prev_contains = &subexpressions_var[prev_v][subexpr];
//                     let uses_subexpr_through_prev = Bool::and(&[&uses_prev, prev_contains]);

//                     contains_subexpr = Bool::or(&[&contains_subexpr, &uses_subexpr_through_prev]);
//                 }
//                 sub_vars.push(contains_subexpr);
//             }
//             subexpressions_var.push(sub_vars);
//         }

//         for e in 0..rows_expr {
//             for subexpr in 0..coeffs_and_vars.len() {
//                 let mut used = Bool::from_bool(false);

//                 for v in 0..rows_vars {
//                     used = Bool::or(&[
//                         &used,
//                         &Bool::and(&[&get_expr_uses(e, v), &subexpressions_var[v][subexpr]]),
//                     ]);
//                 }

//                 // If the initial expression contains this subexpression, it must be used by the transformed expression directly or by a variable that it uses
//                 if vars_per_expression[e][subexpr] {
//                     assert_tracked!(
//                         solver,
//                         used,
//                         format!("Subexpression contained in expression: e{} subexpr{}", e, subexpr)
//                     );
//                 }
//                 // Otherwise it must not be used by the transformed expression or any variable that it uses
//                 else {
//                     assert_tracked!(
//                         solver,
//                         used.not(),
//                         format!(
//                             "Subexpression not contained in expression: e{} subexpr{}",
//                             e, subexpr
//                         )
//                     );
//                 }
//             }
//         }

//         // Substituted by: each expression at the end just has 1 variable. If it uses one variable, it cannot use any of the following variables
//         for e in 0..rows_expr {
//             for c in 0..cols_expr {
//                 let used = get_expr_uses(e, c);

//                 for next in c + 1..cols_expr {
//                     assert_tracked!(
//                         solver,
//                         Bool::or(&[&used.not(), &get_expr_uses(e, next).not()]),
//                         format!("If c used in e, next no: e{} c{} next{}", e, c, next)
//                     );
//                 }
//             }
//         }

//         // An expression just uses non empty variables
//         for e in 0..rows_expr {
//             for v in 0..rows_vars {
//                 let mut empty_var = Bool::from_bool(true);

//                 for c in 0..cols_vars {
//                     let selected = get_v_composition(v, c);
//                     empty_var = Bool::and(&[&empty_var, &selected.not()]);
//                 }

//                 let expr_uses_aux = get_expr_uses(e, v);

//                 // Or it does not use it, or if it uses is because the variable is not empty
//                 assert_tracked!(
//                     solver,
//                     Bool::or(&[&expr_uses_aux.not(), &empty_var.not()]),
//                     format!("Expressions just use non empty vars: e{} v{}", e, v)
//                 );
//             }
//         }

//         // Impose a saved solution for poseidon3
//         // let json_path = r"C:\Users\paula\OneDrive\Documentos\Personal\MASTER METODOS FORMALES\PLI\back_circom\variables_simplification.json";
//         // let json_contents = fs::read_to_string(json_path)
//         //     .expect("failed to read variables_simplification.json");
//         // let cluster_counts =
//         //     json::parse(&json_contents).expect("failed to parse variables_simplification.json");
//         // let max_vars = cluster_counts
//         //     .members()
//         //     .find(|entry| entry["cluster_id"].as_usize() == Some(cluster_id))
//         //     .and_then(|entry| entry["variables_introduced"].as_usize())
//         //     .expect("cluster variable count is missing from variables_simplification.json") + cluster.len();

//         // for v in max_vars..rows_vars {
//         //     for c in 0..cols_vars {
//         //         assert_tracked!(solver, &get_v_composition(v, c).not(), format!("Do not use var v{} col c{}", v, c));
//         //     }
//         // }

//         for k in 1..rows_vars + 1 {
//             solver.push();

//             for v in 0..k {
//                 let mut used = Bool::from_bool(false);
//                 for col in 0..cols_vars {
//                     used = Bool::or(&[&used, &get_v_composition(v, col)]);
//                 }
//                 solver.assert(&used);
//             }

//             for v in k..rows_vars {
//                 // solver.assert(&row_nonempty[v].not());
//                 for col in 0..cols_vars {
//                     solver.assert(&get_v_composition(v, col).not());
//                 }
//             }

//             match solver.check() {
//                 SatResult::Sat => {
//                     let mut model = solver.get_model().expect("SAT result must have a model");
//                     let is_selected = |variable: &Bool| {
//                         model
//                             .eval(variable, true)
//                             .and_then(|value| value.as_bool())
//                             .unwrap_or(false)
//                     };
//                     let mut created_variables = (0..rows_vars)
//                         .filter(|v| {
//                             (0..cols_vars).any(|c| {
//                                 model
//                                     .eval(&vars_composition[v * cols_vars + c], true)
//                                     .and_then(|value| value.as_bool())
//                                     .unwrap_or(false)
//                             })
//                         })
//                         .count();

//                     let mut model_aux_signals = vec![None; rows_vars];
//                     for v in 0..rows_vars {
//                         let selected_sources: Vec<usize> = (0..cols_vars)
//                             .filter(|c| is_selected(&vars_composition[v * cols_vars + c]))
//                             .collect();
//                         if selected_sources.is_empty() {
//                             continue;
//                         }

//                         let source = |column: usize, model_aux_signals: &[Option<usize>]| {
//                             if column < coeffs_and_vars.len() {
//                                 (coeffs_and_vars[column].0, coeffs_and_vars[column].1.clone())
//                             } else {
//                                 let previous_aux = column - coeffs_and_vars.len();
//                                 (model_aux_signals[previous_aux].unwrap(), BigInt::from(1))
//                             }
//                         };
//                         let (signal_a, coeff_a) = source(selected_sources[0], &model_aux_signals);
//                         let (signal_b, coeff_b) = source(selected_sources[1], &model_aux_signals);
//                         let pair = (signal_a, signal_b, coeff_a, coeff_b);
//                         let is_new_auxiliary = !aux_signals.contains_key(&pair);
//                         let auxiliary = apply_pair_to_cluster(
//                             storage,
//                             cluster,
//                             expression,
//                             pair,
//                             aux_signals,
//                             next_aux,
//                             non_linear_map,
//                             field,
//                         );
//                         if is_new_auxiliary {
//                             let definition_id = storage
//                                 .get_ids()
//                                 .last()
//                                 .copied()
//                                 .expect("new auxiliary must have a defining constraint");
//                             auxiliary_constraint_ids.insert(auxiliary, definition_id);
//                         }
//                         model_aux_signals[v] = Some(auxiliary);
//                     }

//                     if created_variables > 0 {
//                         println!("New constraints:");
//                         let mut introduced = 0;
//                         for v in 0..created_variables {
//                             let mut terms = Vec::new();
//                             for c in 0..cols_vars {
//                                 if !is_selected(&vars_composition[v * cols_vars + c]) {
//                                     continue;
//                                 }

//                                 if c < coeffs_and_vars.len() {
//                                     let (signal, coefficient) = &coeffs_and_vars[c];
//                                     terms.push(format!("{} * x{}", coefficient, signal));
//                                 } else {
//                                     let previous_aux = c - coeffs_and_vars.len();
//                                     terms.push(format!(
//                                         "x{}",
//                                         model_aux_signals[previous_aux].unwrap()
//                                     ));
//                                 }
//                             }

//                             if !terms.is_empty() {
//                                 let auxiliary = model_aux_signals[v].unwrap();
//                                 println!("  x{} = {}", auxiliary, terms.join(" + "));
//                                 introduced += 1;
//                             }
//                         }

//                         println!("Introduced variables ({}):", introduced);
//                         for v in 0..created_variables {
//                             println!("  x{}", model_aux_signals[v].unwrap());
//                         }

//                         println!("Transformed expressions:");
//                         for e in 0..rows_expr {
//                             let expression_id = cluster[e];
//                             let mut terms = Vec::new();
//                             if let Some(constant) = expression[expression_id].1.get(&0) {
//                                 if constant != &BigInt::from(0) {
//                                     terms.push(constant.to_string());
//                                 }
//                             }

//                             for v in 0..rows_vars {
//                                 if is_selected(&expr_use_vars[e * cols_expr + v]) {
//                                     terms.push(format!("x{}", model_aux_signals[v].unwrap()));
//                                 }
//                             }

//                             println!("  expression {}: {}", expression_id, terms.join(" + "));
//                         }
//                     }

//                     break;
//                 }
//                 SatResult::Unsat => {
//                     println!("\nVariable optimization: UNSAT with k = {}", k);
//                     // println!("\nVariable optimization: UNSAT");

//                     // let unsat_core = solver.get_unsat_core();

//                     // println!(
//                     //     "\nUnsatisfiable Core ({} constraints):",
//                     //     unsat_core.len()
//                     // );

//                     // for core_constraint in &unsat_core {
//                     //     let core_name = core_constraint.to_string();

//                     //     for (tracking_name, description) in &tracked_assertions {
//                     //         if tracking_name == &core_name {
//                     //             println!("  - {}", description);
//                     //             break;
//                     //         }
//                     //     }
//                     // }

//                     solver.pop(1);
//                     continue;
//                 }
//                 SatResult::Unknown => {
//                     println!("\nVariable optimization: UNKNOWN with k = {}", k);
//                     // println!("\nVariable optimization: UNKNOWN");
//                     solver.pop(1);
//                     break;
//                 }
//             }
//         }
//     })
// }

// fn variables_optimization_bitwuzla(storage: &mut ConstraintStorage, expression: &[(usize, BTreeMap<usize, BigInt>, usize)], cluster: &[usize], aux_signals: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>,
// next_aux: &mut usize, non_linear_map: &mut SignalToConstraints, field: &BigInt, cluster_id: usize, auxiliary_constraint_ids: &mut BTreeMap<usize, usize>) {

//     let mut coeffs_and_vars: Vec<(usize, BigInt)> = Vec::new();

//     for &expression_id in cluster {
//         for (var, coeff) in &expression[expression_id].1 {
//             if *var == 0 || coeff == &BigInt::from(0) {
//                 continue;
//             }

//             let pair = (*var, coeff.clone());
//             if !coeffs_and_vars.contains(&pair) {
//                 coeffs_and_vars.push(pair);
//             }
//         }
//     }

//     let mut vars_per_expression: Vec<Vec<bool>> = Vec::new();

//     for &expression_id in cluster {
//         let expression_coeffs = &expression[expression_id].1;
//         let mut v = Vec::new();

//         for (var, coeff) in &coeffs_and_vars {
//             v.push(expression_coeffs.get(var) == Some(coeff));
//         }

//         vars_per_expression.push(v);
//     }

//     let mut bound = cluster.len();

//     for &expression_id in cluster {
//         bound += expression[expression_id].2;
//     }

//     unsafe {
//         let tm = bitwuzla_term_manager_new();
//         let options = bitwuzla_options_new();
//         bitwuzla_set_option(options, BITWUZLA_OPT_PRODUCE_MODELS, 1);

//         let solver = bitwuzla_new(tm, options);
//         bitwuzla_options_delete(options);

//         let bool_sort = bitwuzla_mk_bool_sort(tm);
//         let true_term = bitwuzla_mk_true(tm);
//         let false_term = bitwuzla_mk_false(tm);

//         let mk_nary = |kind: BitwuzlaKind, mut args: Vec<BitwuzlaTerm>| -> BitwuzlaTerm {
//             if args.is_empty() {
//                 return if kind == BITWUZLA_KIND_AND {
//                     true_term
//                 }
//                 else {
//                     false_term
//                 };
//             }
//             if args.len() == 1 && kind != BITWUZLA_KIND_NOT {
//                 return args[0];
//             }
//             bitwuzla_mk_term(tm, kind, args.len() as u32, args.as_mut_ptr())
//         };

//         let mk_not = |term: BitwuzlaTerm| -> BitwuzlaTerm {
//             mk_nary(BITWUZLA_KIND_NOT, vec![term])
//         };

//         let mk_and = |terms: Vec<BitwuzlaTerm>| -> BitwuzlaTerm {
//             mk_nary(BITWUZLA_KIND_AND, terms)
//         };

//         let mk_or = |terms: Vec<BitwuzlaTerm>| -> BitwuzlaTerm {
//             mk_nary(BITWUZLA_KIND_OR, terms)
//         };

//         let mk_implies = |a: BitwuzlaTerm, b: BitwuzlaTerm| -> BitwuzlaTerm {
//             mk_nary(BITWUZLA_KIND_IMPLIES, vec![a, b])
//         };

//         let mk_equal = |a: BitwuzlaTerm, b: BitwuzlaTerm| -> BitwuzlaTerm {
//             mk_nary(BITWUZLA_KIND_EQUAL, vec![a, b])
//         };

//         let mut assertion_id = 0usize;

//         let mut new_bool = |name: String| -> BitwuzlaTerm {
//             let symbol = CString::new(name).unwrap();
//             let term = bitwuzla_mk_const(tm, bool_sort, symbol.as_ptr());
//             assertion_id += 1;
//             term
//         };

//         let assert_formula = |formula: BitwuzlaTerm| {
//             bitwuzla_assert(solver, formula);
//         };

//         let is_selected = |variable: BitwuzlaTerm| -> bool {
//             let value = bitwuzla_get_value(solver, variable);
//             bitwuzla_term_is_true(value)
//         };

//         let rows_expr = cluster.len();
//         let cols_expr = bound;

//         let mut expr_use_vars: Vec<BitwuzlaTerm> = Vec::new();
//         for e in 0..rows_expr {
//             for c in 0..cols_expr {
//                 let var = new_bool(format!("expr_{}_uses_var{}", e, c));

//                 expr_use_vars.push(var);
//             }
//         }

//         let get_expr_uses = |r: usize, c: usize| {
//             expr_use_vars[r * cols_expr + c]
//         };

//         let rows_vars = bound;
//         let cols_vars = coeffs_and_vars.len() + bound;

//         let mut vars_composition: Vec<BitwuzlaTerm> = Vec::new();

//         for v in 0..rows_vars {
//             for c in 0..cols_vars {
//                 let var = new_bool(format!("var_{}_uses_{}", v, c));
//                 vars_composition.push(var);
//             }
//         }

//         let get_v_composition = |r: usize, c: usize| {
//             vars_composition[r * cols_vars + c]
//         };

//         // Each new variable can be empty or formed with exactly two original variables or previous declared variables.
//         for v in 0..rows_vars {
//             // At most 2 positions are used for each variable
//             for c in 0..cols_vars {
//                 let c_used = get_v_composition(v, c);
//                 for c_next in c+1..cols_vars {
//                     let both_used = mk_and(vec![get_v_composition(v, c_next), c_used]);
//                     for c_not in c_next + 1..cols_vars {
//                         let c_not_used = get_v_composition(v, c_not);

//                         assert_formula(mk_or(vec![mk_not(both_used), mk_not(c_not_used)]));
//                     }
//                 }
//             }

//             // At least 2 positions or 0 are used
//             let mut is_empty = true_term;

//             for c in 0..cols_vars {
//                 is_empty = mk_and(vec![is_empty, mk_not(get_v_composition(v, c))]);
//             }

//             for c in 0..cols_vars {
//                 let current = get_v_composition(v, c);
//                 let mut another_used = false_term;
//                 for other_c in 0..cols_vars {
//                     if other_c != c {
//                         another_used = mk_or(vec![another_used, get_v_composition(v, other_c)]);
//                     }
//                 }

//                 assert_formula(mk_or(vec![is_empty, mk_not(current), another_used]));
//             }

//             // If a variable is not empty, it must be used by another variable or a final expression.
//             let mut used_by_another_var = false_term;

//             for next_var in v + 1..rows_vars {
//                 let uses_v = get_v_composition(next_var, coeffs_and_vars.len() + v);
//                 used_by_another_var = mk_or(vec![used_by_another_var, uses_v]);
//             }

//             let mut used_by_final_expr = false_term;

//             for e in 0..rows_expr {
//                 used_by_final_expr = mk_or(vec![used_by_final_expr, get_expr_uses(e, v)]);
//             }

//             assert_formula(mk_or(vec![is_empty, used_by_another_var, used_by_final_expr]));

//             for next in v + 1..rows_vars {
//                 let mut different = false_term;

//                 for c in 0..cols_vars {
//                     let comp_v = get_v_composition(v, c);
//                     let comp_next = get_v_composition(next, c);

//                     different = mk_or(vec![different, mk_not(mk_equal(comp_v, comp_next))]);
//                 }

//                 assert_formula(mk_or(vec![is_empty, different]));
//             }

//             let mut uses_another_var = false_term;

//             for c in coeffs_and_vars.len()..v {
//                 uses_another_var = mk_or(vec![uses_another_var, get_v_composition(v, c)]);
//             }

//             for next in v + 1..rows_vars {
//                 let mut next_var_uses_another_var = false_term;
//                 let mut next_is_empty = true_term;

//                 for c in coeffs_and_vars.len()..next {
//                     let comp_next = get_v_composition(next, c);

//                     next_var_uses_another_var = mk_or(vec![next_var_uses_another_var, comp_next]);
//                     next_is_empty = mk_and(vec![next_is_empty, mk_not(comp_next)]);
//                 }

//                 assert_formula(mk_or(vec![mk_not(uses_another_var), next_is_empty, next_var_uses_another_var]));
//             }

//             // Two terms with the same variables cannot be used in the same auxiliary variable.
//             for first in 0..coeffs_and_vars.len() {
//                 for second in first + 1..coeffs_and_vars.len() {
//                     if coeffs_and_vars[first].0 == coeffs_and_vars[second].0 {
//                         assert_formula(mk_or(vec![mk_not(get_v_composition(v, first)), mk_not(get_v_composition(v, second))]));
//                     }
//                 }
//             }
//         }

//         // Empty variables
//         let mut empty: Vec<BitwuzlaTerm> = Vec::new();

//         for v in 0..rows_vars {
//             let mut nots = Vec::new();

//             for c in 0..cols_vars {
//                 nots.push(mk_not(get_v_composition(v, c)));
//             }

//             empty.push(mk_and(nots));
//         }

//         // Ordered by its maximum column
//         for var in 0..rows_vars.saturating_sub(1) {
//             for c in 0..cols_vars {
//                 let mut lits = Vec::new();
//                 for k in c..cols_vars {
//                     lits.push(get_v_composition(var + 1, k));
//                 }

//                 lits.push(empty[var + 1]);

//                 assert_formula(mk_implies(get_v_composition(var, c), mk_or(lits)));
//             }
//         }

//         // Each new variable can only use previous variables
//         for v in 0..rows_vars {
//             for c in coeffs_and_vars.len() + v..cols_vars {
//                 assert_formula(mk_not(get_v_composition(v, c)));
//             }
//         }

//         // Empty variables must be at the end
//         for v in 0..rows_vars.saturating_sub(1) {
//             let mut empty_var = true_term;
//             let mut empty_next = true_term;

//             for c in 0..cols_vars {
//                 let selected_v = get_v_composition(v, c);
//                 empty_var = mk_and(vec![empty_var, mk_not(selected_v)]);

//                 let selected_next = get_v_composition(v + 1, c);
//                 empty_next = mk_and(vec![empty_next, mk_not(selected_next)]);
//             }

//             assert_formula(mk_or(vec![mk_not(empty_var), empty_next]));
//         }

//         let mut subexpressions_var: Vec<Vec<BitwuzlaTerm>> = Vec::new();

//         for v in 0..rows_vars {
//             let mut sub_vars = Vec::new();
//             for subexpr in 0..coeffs_and_vars.len() {
//                 let mut contains_subexpr = get_v_composition(v, subexpr);

//                 for prev_v in 0..v {
//                     let uses_prev = get_v_composition(v, coeffs_and_vars.len() + prev_v);
//                     let prev_contains = subexpressions_var[prev_v][subexpr];
//                     let uses_subexpr_through_prev = mk_and(vec![uses_prev, prev_contains]);
//                     contains_subexpr = mk_or(vec![contains_subexpr, uses_subexpr_through_prev]);
//                 }

//                 sub_vars.push(contains_subexpr);
//             }

//             subexpressions_var.push(sub_vars);
//         }

//         for e in 0..rows_expr {
//             for subexpr in 0..coeffs_and_vars.len() {
//                 let mut used = false_term;

//                 for v in 0..rows_vars {
//                     used = mk_or(vec![used, mk_and(vec![get_expr_uses(e, v), subexpressions_var[v][subexpr]])]);
//                 }

//                 if vars_per_expression[e][subexpr] {
//                     assert_formula(used);
//                 }
//                 else {
//                     assert_formula(mk_not(used));
//                 }
//             }
//         }

//         // Each final expression uses at most one auxiliary variable
//         for e in 0..rows_expr {
//             for c in 0..cols_expr {
//                 let used = get_expr_uses(e, c);

//                 for next in c + 1..cols_expr {
//                     assert_formula(mk_or(vec![mk_not(used), mk_not(get_expr_uses(e, next))]));
//                 }
//             }
//         }

//         // An expression only uses non-empty variables
//         for e in 0..rows_expr {
//             for v in 0..rows_vars {
//                 let mut empty_var = true_term;

//                 for c in 0..cols_vars {
//                     empty_var = mk_and(vec![empty_var, mk_not(get_v_composition(v, c))]);
//                 }

//                 let expr_uses_aux = get_expr_uses(e, v);
//                 assert_formula(mk_or(vec![mk_not(expr_uses_aux), mk_not(empty_var)]));
//             }
//         }

//         // Incremental minimization of auxiliary variables
//         for k in 1..rows_vars + 1 {
//             bitwuzla_push(solver, 1);

//             for v in 0..k {
//                 let mut used = false_term;

//                 for col in 0..cols_vars {
//                     used = mk_or(vec![used, get_v_composition(v, col)]);
//                 }

//                 bitwuzla_assert(solver, used);
//             }

//             for v in k..rows_vars {
//                 for col in 0..cols_vars {
//                     bitwuzla_assert(solver, mk_not(get_v_composition(v, col)));
//                 }
//             }

//             match bitwuzla_check_sat(solver) {
//                 BITWUZLA_SAT => {

//                     println!("[Bitwuzla] Cluster {} -> SAT with k = {}", cluster_id, k);
//                     let mut created_variables = 0usize;

//                     for v in 0..rows_vars {
//                         let mut used = false;

//                         for c in 0..cols_vars {
//                             if is_selected(vars_composition[v * cols_vars + c]) {
//                                 used = true;
//                                 break;
//                             }
//                         }

//                         if used {
//                             created_variables += 1;
//                         }
//                     }

//                     let mut model_aux_signals = vec![None; rows_vars];

//                     for v in 0..rows_vars {
//                         let mut selected_sources = Vec::new();

//                         for c in 0..cols_vars {
//                             if is_selected(vars_composition[v * cols_vars + c]) {
//                                 selected_sources.push(c);
//                             }
//                         }

//                         if selected_sources.is_empty() {continue;}

//                         let source = |column: usize, model_aux_signals: &[Option<usize>]| -> (usize, BigInt) {
//                             if column < coeffs_and_vars.len() {
//                                 (
//                                     coeffs_and_vars[column].0,
//                                     coeffs_and_vars[column].1.clone(),
//                                 )
//                             } else {
//                                 let previous_aux = column - coeffs_and_vars.len();
//                                 (
//                                     model_aux_signals[previous_aux]
//                                         .unwrap(),
//                                     BigInt::from(1),
//                                 )
//                             }
//                         };

//                         let (signal_a, coeff_a) = source(
//                             selected_sources[0],
//                             &model_aux_signals,
//                         );

//                         let (signal_b, coeff_b) = source(
//                             selected_sources[1],
//                             &model_aux_signals,
//                         );

//                         let pair = (
//                             signal_a,
//                             signal_b,
//                             coeff_a,
//                             coeff_b,
//                         );

//                         let is_new_auxiliary =
//                             !aux_signals.contains_key(&pair);

//                         let auxiliary = apply_pair_to_cluster(
//                             storage,
//                             cluster,
//                             expression,
//                             pair,
//                             aux_signals,
//                             next_aux,
//                             non_linear_map,
//                             field,
//                         );

//                         if is_new_auxiliary {
//                             let definition_id = storage
//                                 .get_ids()
//                                 .last()
//                                 .copied()
//                                 .expect(
//                                     "new auxiliary must have a defining constraint",
//                                 );

//                             auxiliary_constraint_ids.insert(
//                                 auxiliary,
//                                 definition_id,
//                             );
//                         }

//                         model_aux_signals[v] = Some(auxiliary);
//                     }

//                     if created_variables > 0 {
//                         // println!("New constraints:");

//                         let mut introduced = 0;

//                         for v in 0..created_variables {
//                             let mut terms = Vec::new();

//                             for c in 0..cols_vars {
//                                 if !is_selected(
//                                     vars_composition[v * cols_vars + c],
//                                 ) {
//                                     continue;
//                                 }

//                                 if c < coeffs_and_vars.len() {
//                                     let (signal, coefficient) =
//                                         &coeffs_and_vars[c];

//                                     terms.push(format!(
//                                         "{} * x{}",
//                                         coefficient,
//                                         signal
//                                     ));
//                                 } else {
//                                     let previous_aux =
//                                         c - coeffs_and_vars.len();

//                                     terms.push(format!(
//                                         "x{}",
//                                         model_aux_signals[previous_aux]
//                                             .unwrap()
//                                     ));
//                                 }
//                             }

//                             if !terms.is_empty() {
//                                 let auxiliary =
//                                     model_aux_signals[v].unwrap();

//                                 // println!(
//                                 //     "  x{} = {}",
//                                 //     auxiliary,
//                                 //     terms.join(" + ")
//                                 // );

//                                 introduced += 1;
//                             }
//                         }

//                         // println!(
//                         //     "Introduced variables ({}):",
//                         //     introduced
//                         // );

//                         for v in 0..created_variables {
//                             // println!(
//                             //     "  x{}",
//                             //     model_aux_signals[v].unwrap()
//                             // );
//                         }

//                         // println!("Transformed expressions:");

//                         for e in 0..rows_expr {
//                             let expression_id = cluster[e];
//                             let mut terms = Vec::new();

//                             if let Some(constant) =
//                                 expression[expression_id].1.get(&0)
//                             {
//                                 if constant != &BigInt::from(0) {
//                                     terms.push(constant.to_string());
//                                 }
//                             }

//                             for v in 0..rows_vars {
//                                 if is_selected(get_expr_uses(e, v)) {
//                                     terms.push(format!(
//                                         "x{}",
//                                         model_aux_signals[v].unwrap()
//                                     ));
//                                 }
//                             }

//                             // println!(
//                             //     "  expression {}: {}",
//                             //     expression_id,
//                             //     terms.join(" + ")
//                             // );
//                         }
//                     }

//                     break;
//                 }

//                 BITWUZLA_UNSAT => {
//                     println!(
//                         "\nVariable optimization: UNSAT with k = {}",
//                         k
//                     );

//                     bitwuzla_pop(solver, 1);
//                     continue;
//                 }

//                 BITWUZLA_UNKNOWN => {
//                     println!(
//                         "\nVariable optimization: UNKNOWN with k = {}",
//                         k0
//                     );

//                     bitwuzla_pop(solver, 1);
//                     break;
//                 }

//                 _ => {
//                     bitwuzla_pop(solver, 1);
//                     break;
//                 }
//             }
//         }

//         // Release Bitwuzla resources
//         bitwuzla_delete(solver);
//         bitwuzla_term_manager_delete(tm);
//     }
// }

fn replace_pair_in_expression(
    expression: &mut BTreeMap<usize, BigInt>,
    pair: &(usize, usize, BigInt, BigInt),
    auxiliary: usize,
    field: &BigInt,
) -> bool {
    let (signal_a, signal_b, pair_coeff_a, pair_coeff_b) = pair;

    let (coeff_a, coeff_b) = match (expression.get(signal_a), expression.get(signal_b)) {
        (Some(coeff_a), Some(coeff_b)) => (coeff_a, coeff_b),
        _ => return false,
    };
    
    if modular_arithmetic::mul(coeff_b, pair_coeff_a, field) != modular_arithmetic::mul(coeff_a, pair_coeff_b, field) {
        return false;
    }

    let factor = if *pair_coeff_a == BigInt::from(1) {
        coeff_a.clone()
    } else {
        match modular_arithmetic::div(coeff_a, pair_coeff_a, field) {
            Ok(factor) => factor,
            Err(_) => return false,
        }
    };

    expression.remove(signal_a);
    expression.remove(signal_b);
    expression.insert(auxiliary, factor);

    true
}

fn greedy_variables_upper_bound(
    expressions: &[(usize, BTreeMap<usize, BigInt>, usize)],
    cluster: &[usize],
    field: &BigInt,
) -> Vec<((usize, usize, BigInt, BigInt), usize)> {
    let mut cluster_expressions: Vec<(usize, BTreeMap<usize, BigInt>, usize)> =
        cluster.iter().map(|&expression_id| expressions[expression_id].clone()).collect();

    let expression_ids: Vec<usize> = (0..cluster_expressions.len()).collect();
    let (mut pairs_by_expression, mut occurences, mut pairs_by_frequency) =
        count_variable_pairs(&expression_ids, &cluster_expressions, field);

    let mut next_signal = cluster_expressions
        .iter()
        .flat_map(|(_, expression, _)| expression.keys())
        .max()
        .copied()
        .unwrap_or(0)
        + 1;
    let mut greedy_solution = Vec::new();
    let mut finalizing_single_occurrence_pairs = false;

    loop {
        let selected = if finalizing_single_occurrence_pairs {
            select_any_occurrence_pair(&occurences).map(|(pair, _)| (pair, 1))
        } else {
            select_most_frequent_pair(&pairs_by_frequency)
        };
        let Some((pair, _)) = selected else {
            if !finalizing_single_occurrence_pairs {
                finalizing_single_occurrence_pairs = true;
                continue;
            }
            break;
        };

        let mut applied = false;

        // for expression_id in 0..cluster_expressions.len() {
        let occurrence_ids: Vec<usize> = occurences
            .get(&pair)
            .map(|expression_ids| expression_ids.iter().copied().collect())
            .unwrap_or_default();

        for expression_id in occurrence_ids {
            if !replace_pair_in_expression(
                &mut cluster_expressions[expression_id].1,
                &pair,
                next_signal,
                field,
            ) {
                continue;
            }

            applied = true;

            for old_pair in &pairs_by_expression[expression_id] {
                // remove_pair_frequency(old_pair, &mut frequencies, &mut pairs_by_frequency);
                remove_pair_frequency(
                    old_pair,
                    expression_id,
                    &mut occurences,
                    &mut pairs_by_frequency,
                );
            }

            let new_pairs = get_expression_pairs(&cluster_expressions[expression_id].1, field);

            for new_pair in &new_pairs {
                // add_pair_frequency(new_pair.clone(), &mut frequencies, &mut pairs_by_frequency);
                add_pair_frequency(
                    new_pair.clone(),
                    expression_id,
                    &mut occurences,
                    &mut pairs_by_frequency,
                );
            }

            pairs_by_expression[expression_id] = new_pairs;
        }

        if !applied {
            break;
        }

        greedy_solution.push((pair, next_signal));
        next_signal += 1;
    }

    greedy_solution
}

struct SatClusterModel {
    k: usize,
    model: std::collections::HashMap<i32, bool>,
    greedy_solution: Vec<((usize, usize, BigInt, BigInt), usize)>,
    coeffs_and_vars: Vec<(usize, BigInt)>,
    vars_composition: Vec<i32>,
    expr_use_vars: Vec<i32>,
    rows_expr: usize,
    cols_expr: usize,
    rows_vars: usize,
    cols_vars: usize,
}

enum ClusterSolution {
    // Any auxiliary variable needed
    NoAuxiliaries,
    // SAT solution
    Sat(SatClusterModel),
    // Any solution better than the greedy one
    Greedy { bound: usize, solution: Vec<((usize, usize, BigInt, BigInt), usize)> },
}

struct SolvedCluster {
    solution: ClusterSolution,
    log: String,
}

fn solve_cluster_cadical(
    expression: &[(usize, BTreeMap<usize, BigInt>, usize)],
    cluster: &[usize],
    // aux_signals: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>,
    // next_aux: &mut usize,
    // non_linear_map: &mut SignalToConstraints,
    field: &BigInt,
    cluster_id: usize,
    greedy_solution: Vec<((usize, usize, BigInt, BigInt), usize)>, // auxiliary_constraint_ids: &mut BTreeMap<usize, usize>,
                                                                   // cadical_output: &mut dyn IoWrite,
) -> SolvedCluster {
    let mut cadical_log_buffer = String::new();
    macro_rules! cadical_log {
        ($($argument:tt)*) => {
        writeln!(cadical_log_buffer, $($argument)*)
            .expect("Failed to write CaDiCaL SAT log to buffer")
        };
    }

    let mut constraints_ids = Vec::new();
    let mut coeffs_and_vars: Vec<(usize, BigInt)> = Vec::new();

    for &expression_id in cluster {
        let constraint_id = expression[expression_id].0;

        if !constraints_ids.contains(&constraint_id) {
            constraints_ids.push(constraint_id);
        }

        for (var, coeff) in &expression[expression_id].1 {
            if *var == 0 || coeff == &BigInt::from(0) {
                continue;
            }

            let pair = (*var, coeff.clone());

            if !coeffs_and_vars.contains(&pair) {
                coeffs_and_vars.push(pair);
            }
        }
    }

    let mut vars_per_expression: Vec<Vec<bool>> = Vec::new();

    for &expression_id in cluster {
        let expression_coeffs = &expression[expression_id].1;
        let mut v = Vec::new();

        for (var, coeff) in &coeffs_and_vars {
            let present = expression_coeffs.get(var) == Some(coeff);
            v.push(present);
        }

        vars_per_expression.push(v);
    }

    // let mut bound = cluster.len();

    // for &expression_id in cluster {
    //     bound += expression[expression_id].2;
    // }

    // let greedy_solution = greedy_variables_upper_bound(expression, cluster, field);
    let bound = greedy_solution.len();

    if bound == 0 {
        cadical_log!(
            "[Cadical] Cluster {} -> Greedy solution uses no auxiliary variables",
            cluster_id
        );
        // return;
        return SolvedCluster { solution: ClusterSolution::NoAuxiliaries, log: cadical_log_buffer };
    }

    let mut solver: CadicalSolver<CadicalTimeout> = CadicalSolver::default();
    solver.set_callbacks(Some(CadicalTimeout::new(300.0)));

    // SAT variable 1 == TRUE and -1 == FALSE
    solver.add_clause([1]);
    let mut next_sat_var: i32 = 2;

    // Create a new SAT var
    macro_rules! new_sat_var {
        () => {{
            let var = next_sat_var;
            next_sat_var += 1;
            var
        }};
    }

    // Create a SAT var equivalent to the conjunction
    macro_rules! sat_and {
        ($lits:expr) => {{
            let lits: Vec<i32> = $lits;
            if lits.is_empty() {
                1
            } else if lits.len() == 1 {
                lits[0]
            } else {
                let result = new_sat_var!();
                for lit in &lits {
                    solver.add_clause([-result, *lit]);
                }
                let mut clause = vec![result];

                for lit in &lits {
                    clause.push(-*lit);
                }
                solver.add_clause(clause);
                result
            }
        }};
    }

    macro_rules! sat_or {
        ($lits:expr) => {{
            let lits: Vec<i32> = $lits;

            if lits.is_empty() {
                -1
            } else if lits.len() == 1 {
                lits[0]
            } else {
                let result = new_sat_var!();

                for lit in &lits {
                    solver.add_clause([-*lit, result]);
                }

                let mut clause = vec![-result];

                for lit in &lits {
                    clause.push(*lit);
                }

                solver.add_clause(clause);

                result
            }
        }};
    }

    macro_rules! sat_xor {
        ($a:expr, $b:expr) => {{
            let a = $a;
            let b = $b;

            let result = new_sat_var!();

            solver.add_clause([a, b, -result]);
            solver.add_clause([-a, -b, -result]);
            solver.add_clause([a, -b, result]);
            solver.add_clause([-a, b, result]);

            result
        }};
    }

    let rows_expr = cluster.len();
    let cols_expr = bound;
    let mut expr_use_vars = Vec::new();

    for e in 0..rows_expr {
        for c in 0..cols_expr {
            let var = new_sat_var!();
            expr_use_vars.push(var);
        }
    }

    let get_expr_uses = |r: usize, c: usize| expr_use_vars[r * cols_expr + c];

    let rows_vars = bound;
    let cols_vars = coeffs_and_vars.len() + bound;

    let mut vars_composition = Vec::new();

    for v in 0..rows_vars {
        for c in 0..cols_vars {
            let var = new_sat_var!();
            vars_composition.push(var);
        }
    }

    let get_v_composition = |r: usize, c: usize| vars_composition[r * cols_vars + c];

    // non_empty
    let mut row_nonempty = Vec::new();

    for v in 0..rows_vars {
        let mut lits = Vec::new();

        for c in 0..cols_vars {
            lits.push(get_v_composition(v, c));
        }

        row_nonempty.push(sat_or!(lits));
    }

    // Empty or formed with exactly 2 variables
    for v in 0..rows_vars {
        // At most 2 variables
        for c in 0..cols_vars {
            let c_used = get_v_composition(v, c);

            for c_next in c + 1..cols_vars {
                let c_next_used = get_v_composition(v, c_next);
                for c_not in c_next + 1..cols_vars {
                    let c_not_used = get_v_composition(v, c_not);
                    solver.add_clause([-c_used, -c_next_used, -c_not_used]);
                }
            }
        }

        // At least 2
        for c in 0..cols_vars {
            let current = get_v_composition(v, c);
            let mut another_used = Vec::new();

            for other_c in 0..cols_vars {
                if other_c != c {
                    another_used.push(get_v_composition(v, other_c));
                }
            }

            let another_used = sat_or!(another_used);
            solver.add_clause([-row_nonempty[v], -current, another_used]);
        }

        // If non empty, it is used by someone
        let mut used_by_another_var = Vec::new();

        for next_var in (v + 1)..rows_vars {
            let uses_v = get_v_composition(next_var, coeffs_and_vars.len() + v);

            used_by_another_var.push(uses_v);
        }

        let mut used_by_final_expr = Vec::new();

        for e in 0..rows_expr {
            let uses_v = get_expr_uses(e, v);
            used_by_final_expr.push(uses_v);
        }

        let mut used_by_someone = used_by_another_var;
        used_by_someone.extend(used_by_final_expr);

        let used_by_someone = sat_or!(used_by_someone);

        solver.add_clause([-row_nonempty[v], used_by_someone]);

        // Cannot exist 2 variables with the same composition
        for next in (v + 1)..rows_vars {
            let mut different = Vec::new();

            for c in 0..cols_vars {
                let comp_v = get_v_composition(v, c);
                let comp_next = get_v_composition(next, c);

                different.push(sat_xor!(comp_v, comp_next));
            }

            let different = sat_or!(different);
            solver.add_clause([-row_nonempty[v], different]);
        }

        // First appear the variables that only use factors.
        let mut uses_another_var = Vec::new();

        for c in coeffs_and_vars.len()..v {
            let comp_v = get_v_composition(v, c);
            uses_another_var.push(comp_v);
        }

        let uses_another_var = sat_or!(uses_another_var);

        for next in (v + 1)..rows_vars {
            let mut next_var_uses_another_var = Vec::new();
            let mut next_is_empty = Vec::new();

            for c in coeffs_and_vars.len()..next {
                let comp_next = get_v_composition(next, c);
                next_var_uses_another_var.push(comp_next);
                next_is_empty.push(-comp_next);
            }

            let next_var_uses_another_var = sat_or!(next_var_uses_another_var);
            let next_is_empty = sat_and!(next_is_empty);

            solver.add_clause([-uses_another_var, next_is_empty, next_var_uses_another_var]);
        }

        // Two terms with the same variables cannot be used in the same variable.
        // for first in 0..coeffs_and_vars.len() {
        //     for second in (first + 1)..coeffs_and_vars.len() {
        //         if coeffs_and_vars[first].0 == coeffs_and_vars[second].0 {
        //             solver
        //                 .add_clause([-get_v_composition(v, first), -get_v_composition(v, second)]);
        //         }
        //     }
        // }
    }

    // Empty vars
    let mut empty = Vec::new();

    for v in 0..rows_vars {
        empty.push(-row_nonempty[v]);
    }

    // Ordered by maximum column
    for var in 0..rows_vars.saturating_sub(1) {
        for c in 0..cols_vars {
            let mut clause = Vec::new();
            clause.push(-get_v_composition(var, c));

            for k in c..cols_vars {
                clause.push(get_v_composition(var + 1, k));
            }

            clause.push(empty[var + 1]);
            solver.add_clause(clause);
        }
    }

    // Each new variable can only use previous variables and cannot use itself to create a new variable.
    for v in 0..rows_vars {
        for c in (coeffs_and_vars.len() + v)..cols_vars {
            solver.add_clause([-get_v_composition(v, c)]);
        }
    }

    // Empty vars at the end of the matrix
    for v in 0..rows_vars.saturating_sub(1) {
        solver.add_clause([row_nonempty[v], -row_nonempty[v + 1]]);
    }

    let mut subexpressions_var: Vec<Vec<i32>> = Vec::new();

    for v in 0..rows_vars {
        let mut sub_vars: Vec<i32> = Vec::new();

        for subexpr in 0..coeffs_and_vars.len() {
            let mut contains_terms = Vec::new();

            contains_terms.push(get_v_composition(v, subexpr));

            for prev_v in 0..v {
                let uses_prev = get_v_composition(v, coeffs_and_vars.len() + prev_v);
                let prev_contains = subexpressions_var[prev_v][subexpr];
                let uses_subexpr_through_prev = sat_and!(vec![uses_prev, prev_contains]);

                contains_terms.push(uses_subexpr_through_prev);
            }

            let contains_subexpr = sat_or!(contains_terms);

            sub_vars.push(contains_subexpr);
        }

        subexpressions_var.push(sub_vars);
    }

    // A variable can only represent expressions whose coefficients are proportional over all the signals it contains.
    for c1 in 0..coeffs_and_vars.len() {
        let sig1 = coeffs_and_vars[c1].0;
        for c2 in (c1 + 1)..coeffs_and_vars.len() {
            let sig2 = coeffs_and_vars[c2].0;

            for e1 in 0..rows_expr {
                if !vars_per_expression[e1][c1] || !vars_per_expression[e1][c2] {
                    continue;
                }
                let expr1 = &expression[cluster[e1]].1;
                let ratio1 = match modular_arithmetic::div(&expr1[&sig2], &expr1[&sig1], field) {
                    Ok(r) => r,
                    Err(_) => continue,
                };

                for e2 in (e1 + 1)..rows_expr {
                    if !vars_per_expression[e2][c1] || !vars_per_expression[e2][c2] {
                        continue;
                    }
                    let expr2 = &expression[cluster[e2]].1;
                    let ratio2 = match modular_arithmetic::div(&expr2[&sig2], &expr2[&sig1], field)
                    {
                        Ok(r) => r,
                        Err(_) => continue,
                    };

                    if ratio1 != ratio2 {
                        for v in 0..rows_vars {
                            solver.add_clause([
                                -get_expr_uses(e1, v),
                                -get_expr_uses(e2, v),
                                -subexpressions_var[v][c1],
                                -subexpressions_var[v][c2],
                            ]);
                        }
                    }
                }
            }
        }
    }

    for e in 0..rows_expr {
        for subexpr in 0..coeffs_and_vars.len() {
            let mut used_terms = Vec::new();

            for v in 0..rows_vars {
                let used_by_expr = get_expr_uses(e, v);
                let contains_subexpr = subexpressions_var[v][subexpr];

                let used = sat_and!(vec![used_by_expr, contains_subexpr]);

                used_terms.push(used);
            }

            let used = sat_or!(used_terms);

            if vars_per_expression[e][subexpr] {
                solver.add_clause([used]);
            } else {
                solver.add_clause([-used]);
            }
        }
    }

    // for v in 0..rows_vars {
    //     ///////////////////////
    //     for base_source in 0..coeffs_and_vars.len() {
    //         for previous_aux in 0..v {
    //             solver.add_clause([
    //                 -get_v_composition(v, base_source),
    //                 -get_v_composition(v, coeffs_and_vars.len() + previous_aux),
    //                 -subexpressions_var[previous_aux][base_source],
    //             ]);
    //         }
    //     }

    //     for prev1 in 0..v {
    //         for prev2 in (prev1 + 1)..v {
    //             for subexpr in 0..coeffs_and_vars.len() {
    //                 solver.add_clause([
    //                     -get_v_composition(v, coeffs_and_vars.len() + prev1),
    //                     -get_v_composition(v, coeffs_and_vars.len() + prev2),
    //                     -subexpressions_var[prev1][subexpr],
    //                     -subexpressions_var[prev2][subexpr],
    //                 ]);
    //             }
    //         }
    //     }
    // }

    // Each expression at the end just has 1 variable
    for e in 0..rows_expr {
        for c in 0..cols_expr {
            let used = get_expr_uses(e, c);

            for next in c + 1..cols_expr {
                solver.add_clause([-used, -get_expr_uses(e, next)]);
            }
        }
    }

    // An expression just uses non-empty variables.
    for e in 0..rows_expr {
        for v in 0..rows_vars {
            let expr_uses_aux = get_expr_uses(e, v);
            solver.add_clause([-expr_uses_aux, row_nonempty[v]]);
        }
    }

    let _ = cluster_id;
    let _ = constraints_ids;

    //Model variables to reconstruct the solution if SAT is found
    let mut model_variables = Vec::new();

    model_variables.extend(vars_composition.iter().copied());
    model_variables.extend(expr_use_vars.iter().copied());
    model_variables.extend(row_nonempty.iter().copied());

    for e in 0..rows_expr {
        for v in 0..rows_vars {
            model_variables.push(get_expr_uses(e, v));
        }
    }

    for v in 0..rows_vars {
        for curr in 0..rows_vars {
            if curr < v {
                model_variables.push(get_v_composition(v, coeffs_and_vars.len() + curr));
            }
        }
    }

    // Eliminates duplicate info
    // model_variables.sort_unstable();
    // model_variables.dedup();

    let mut best_k = None;
    let mut best_model: Option<std::collections::HashMap<i32, bool>> = None;

    cadical_log!("[Cadical] Cluster {} -> Greedy solution uses k = {}", cluster_id, bound);

    if bound > 1 {
        for k in (0..bound).rev() {
            let mut assumptions = Vec::new();

            for v in 0..k {
                assumptions.push(row_nonempty[v]);
            }

            for v in k..rows_vars {
                assumptions.push(-row_nonempty[v]);
            }

            cadical_log!("[Cadical] Testing cluster {} with k = {}", cluster_id, k);

            match solver.solve_with(assumptions) {
                Some(true) => {
                    cadical_log!("[Cadical] Cluster {} -> SAT with k = {}", cluster_id, k);

                    // Guardamos el modelo completo que necesitamos para reconstruir.
                    let model: std::collections::HashMap<i32, bool> = model_variables
                        .iter()
                        .map(|&variable| (variable, solver.value(variable).unwrap_or(false)))
                        .collect();

                    best_k = Some(k);
                    best_model = Some(model);
                }

                Some(false) => {
                    cadical_log!("[Cadical] Cluster {} -> UNSAT with k = {}", cluster_id, k);

                    // Como la búsqueda es decreciente, si ya tenemos un SAT,
                    // este UNSAT demuestra que el último SAT encontrado es el mejor.
                    break;
                }

                None => {
                    cadical_log!("[Cadical] Cluster {} -> UNKNOWN with k = {}", cluster_id, k);
                    break;
                }
            }
        }
    }

    let solution = match (best_k, best_model) {
        (Some(k), Some(model)) => ClusterSolution::Sat(SatClusterModel {
            k,
            model,
            greedy_solution: greedy_solution.clone(),
            coeffs_and_vars,
            vars_composition,
            expr_use_vars,
            rows_expr,
            cols_expr,
            rows_vars,
            cols_vars,
        }),
        _ => ClusterSolution::Greedy { bound, solution: greedy_solution },
    };

    // Si encontramos algún modelo SAT, reconstruimos utilizando el modelo guardado.
    // if let (Some(k), Some(model)) = (best_k, best_model) {
    //     cadical_log!(
    //         "[Cadical] Cluster {} -> Best SAT found with k = {}",
    //         cluster_id, k
    //     );

    SolvedCluster { solution, log: cadical_log_buffer }
}

fn record_definition(auxiliary: usize, non_linear_map: &SignalToConstraints, auxiliary_constraint_ids: &mut BTreeMap<usize, usize>) {
    if let Some(&definition_id) = non_linear_map.get(&auxiliary).and_then(|ids| ids.back()) {
        auxiliary_constraint_ids.insert(auxiliary, definition_id);
    }
}

fn apply_cluster_solution(
    storage: &mut ConstraintStorage,
    expression: &[(usize, BTreeMap<usize, BigInt>, usize)],
    cluster: &[usize],
    aux_signals: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>,
    next_aux: &mut usize,
    non_linear_map: &mut SignalToConstraints,
    field: &BigInt,
    cluster_id: usize,
    auxiliary_constraint_ids: &mut BTreeMap<usize, usize>,
    solution: ClusterSolution,
) {
    match solution {
        ClusterSolution::NoAuxiliaries => {}

        ClusterSolution::Sat(sat_model) => {
            println!(
                "[Cadical] Cluster {} -> Applying SAT solution with k = {}",
                cluster_id, sat_model.k
            );

            let SatClusterModel {
                model,
                coeffs_and_vars,
                vars_composition,
                expr_use_vars,
                rows_expr,
                cols_expr,
                rows_vars,
                cols_vars,
                ..
            } = sat_model;
            let is_selected = |variable: i32| model.get(&variable).copied().unwrap_or(false);
            let mut model_aux_signals = vec![None; rows_vars];

            for v in 0..rows_vars {
                let selected_sources: Vec<usize> = (0..cols_vars)
                    .filter(|&c| is_selected(vars_composition[v * cols_vars + c]))
                    .collect();

                if selected_sources.is_empty() {
                    continue;
                }

                assert_eq!(
                    selected_sources.len(),
                    2,
                    "An auxiliary variable must use exactly two sources"
                );

                let source =
                    |column: usize, model_aux_signals: &[Option<usize>]| -> (usize, BigInt) {
                        if column < coeffs_and_vars.len() {
                            coeffs_and_vars[column].clone()
                        } else {
                            let previous_aux = column - coeffs_and_vars.len();
                            (model_aux_signals[previous_aux].unwrap(), BigInt::from(1))
                        }
                    };

                let (signal_a, coeff_a) = source(selected_sources[0], &model_aux_signals);
                let (signal_b, coeff_b) = source(selected_sources[1], &model_aux_signals);
                let mut pair = (signal_a, signal_b, coeff_a, coeff_b);

                if pair.0 > pair.1 {
                    std::mem::swap(&mut pair.0, &mut pair.1);
                    std::mem::swap(&mut pair.2, &mut pair.3);
                }

                let is_new_auxiliary = !aux_signals.contains_key(&pair);
                let (auxiliary, _) = apply_pair_to_cluster(
                    storage,
                    cluster,
                    expression,
                    pair,
                    aux_signals,
                    next_aux,
                    non_linear_map,
                    field,
                );

                if is_new_auxiliary {
                    if let Some(definition_id) = storage.get_ids().last().copied() {
                        record_definition(auxiliary, non_linear_map, auxiliary_constraint_ids);
                    }
                }

                model_aux_signals[v] = Some(auxiliary);
            }

            let created_variables = (0..rows_vars)
                .filter(|&v| {
                    (0..cols_vars).any(|c| is_selected(vars_composition[v * cols_vars + c]))
                })
                .count();

            if created_variables > 0 {
                println!("Transformed expressions:");
                for e in 0..rows_expr {
                    let expression_id = cluster[e];
                    let mut terms = Vec::new();
                    if let Some(constant) = expression[expression_id].1.get(&0) {
                        if constant != &BigInt::from(0) {
                            terms.push(constant.to_string());
                        }
                    }
                    for v in 0..rows_vars {
                        if is_selected(expr_use_vars[e * cols_expr + v]) {
                            terms.push(format!("x{}", model_aux_signals[v].unwrap()));
                        }
                    }
                    println!("  expression {}: {}", expression_id, terms.join(" + "));
                }
            }
        }

        ClusterSolution::Greedy { bound, solution } => {
            println!(
                "[Cadical] Cluster {} -> No SAT model below greedy k = {}; applying greedy solution",
                cluster_id, bound
            );

            let mut greedy_expressions: Vec<(usize, BTreeMap<usize, BigInt>, usize)> =
                cluster.iter().map(|&expression_id| expression[expression_id].clone()).collect();

            let mut signal_index: HashMap<usize, BTreeSet<usize>> = HashMap::new();
            for (id, (_, terms, _)) in greedy_expressions.iter().enumerate() {
                for &signal in terms.keys() {
                    signal_index.entry(signal).or_default().insert(id);
                }
            }

            // let local_cluster: Vec<usize> = (0..greedy_expressions.len()).collect();
            let mut simulated_auxiliaries = BTreeMap::new();

            for (simulated_pair, simulated_auxiliary) in solution {
                let mut signal_a = simulated_auxiliaries
                    .get(&simulated_pair.0)
                    .copied()
                    .unwrap_or(simulated_pair.0);
                let mut signal_b = simulated_auxiliaries
                    .get(&simulated_pair.1)
                    .copied()
                    .unwrap_or(simulated_pair.1);
                let mut coeff_a = simulated_pair.2;
                let mut coeff_b = simulated_pair.3;

                if signal_a > signal_b {
                    std::mem::swap(&mut signal_a, &mut signal_b);
                    std::mem::swap(&mut coeff_a, &mut coeff_b);
                }

                let pair = (signal_a, signal_b, coeff_a, coeff_b);
                let is_new_auxiliary = !aux_signals.contains_key(&pair);
                let candidates: Vec<usize> =
                    match (signal_index.get(&pair.0), signal_index.get(&pair.1)) {
                        (Some(with_a), Some(with_b)) => {
                            with_a.intersection(with_b).copied().collect()
                        }
                        _ => Vec::new(),
                    };
                let (auxiliary, modified_constraint_ids) = apply_pair_to_cluster(
                    storage,
                    &candidates,
                    &greedy_expressions,
                    pair.clone(),
                    aux_signals,
                    next_aux,
                    non_linear_map,
                    field,
                );

                assert!(
                    !modified_constraint_ids.is_empty(),
                    "Greedy pair must modify at least one constraint"
                );
                simulated_auxiliaries.insert(simulated_auxiliary, auxiliary);

                if is_new_auxiliary {
                    record_definition(auxiliary, non_linear_map, auxiliary_constraint_ids);
                }

                // for (_, reconstructed_expression, _) in &mut greedy_expressions {
                //     replace_pair_in_expression(reconstructed_expression, &pair, auxiliary, field);
                // }
                for id in candidates {
                    let terms = &mut greedy_expressions[id].1;
                    if replace_pair_in_expression(terms, &pair, auxiliary, field) {
                        for signal in [pair.0, pair.1] {
                            if let Some(ids) = signal_index.get_mut(&signal) {
                                ids.remove(&id);
                            }
                        }
                        signal_index.entry(auxiliary).or_default().insert(id);
                    }
                }
            }
        }
    }
}

fn variables_optimization_cadical(
    storage: &mut ConstraintStorage,
    expression: &[(usize, BTreeMap<usize, BigInt>, usize)],
    cluster: &[usize],
    aux_signals: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>,
    next_aux: &mut usize,
    non_linear_map: &mut SignalToConstraints,
    field: &BigInt,
    cluster_id: usize,
    auxiliary_constraint_ids: &mut BTreeMap<usize, usize>,
) {
    let mut constraints_ids = Vec::new();
    let mut coeffs_and_vars: Vec<(usize, BigInt)> = Vec::new();

    for &expression_id in cluster {
        let constraint_id = expression[expression_id].0;

        if !constraints_ids.contains(&constraint_id) {
            constraints_ids.push(constraint_id);
        }

        for (var, coeff) in &expression[expression_id].1 {
            if *var == 0 || coeff == &BigInt::from(0) {
                continue;
            }

            let pair = (*var, coeff.clone());

            if !coeffs_and_vars.contains(&pair) {
                coeffs_and_vars.push(pair);
            }
        }
    }

    let mut vars_per_expression: Vec<Vec<bool>> = Vec::new();

    for &expression_id in cluster {
        let expression_coeffs = &expression[expression_id].1;
        let mut v = Vec::new();

        for (var, coeff) in &coeffs_and_vars {
            let present = expression_coeffs.get(var) == Some(coeff);
            v.push(present);
        }

        vars_per_expression.push(v);
    }

    // let mut bound = cluster.len();

    // for &expression_id in cluster {
    //     bound += expression[expression_id].2;
    // }

    let greedy_solution = greedy_variables_upper_bound(expression, cluster, field);
    let bound = greedy_solution.len();

    let timed_out = Arc::new(AtomicBool::new(false));
    let mut solver: CadicalSolver<CadicalTimeout> = CadicalSolver::default();
    solver.set_callbacks(Some(CadicalTimeout::new_with_state(300.0, Arc::clone(&timed_out))));

    // SAT variable 1 == TRUE and -1 == FALSE
    solver.add_clause([1]);
    let mut next_sat_var: i32 = 2;

    // Create a new SAT var
    macro_rules! new_sat_var {
        () => {{
            let var = next_sat_var;
            next_sat_var += 1;
            var
        }};
    }

    // Create a SAT var equivalent to the conjunction
    macro_rules! sat_and {
        ($lits:expr) => {{
            let lits: Vec<i32> = $lits;
            if lits.is_empty() {
                1
            } else if lits.len() == 1 {
                lits[0]
            } else {
                let result = new_sat_var!();
                for lit in &lits {
                    solver.add_clause([-result, *lit]);
                }
                let mut clause = vec![result];

                for lit in &lits {
                    clause.push(-*lit);
                }
                solver.add_clause(clause);
                result
            }
        }};
    }

    macro_rules! sat_or {
        ($lits:expr) => {{
            let lits: Vec<i32> = $lits;

            if lits.is_empty() {
                -1
            } else if lits.len() == 1 {
                lits[0]
            } else {
                let result = new_sat_var!();

                for lit in &lits {
                    solver.add_clause([-*lit, result]);
                }

                let mut clause = vec![-result];

                for lit in &lits {
                    clause.push(*lit);
                }

                solver.add_clause(clause);

                result
            }
        }};
    }

    macro_rules! sat_xor {
        ($a:expr, $b:expr) => {{
            let a = $a;
            let b = $b;

            let result = new_sat_var!();

            solver.add_clause([a, b, -result]);
            solver.add_clause([-a, -b, -result]);
            solver.add_clause([a, -b, result]);
            solver.add_clause([-a, b, result]);

            result
        }};
    }

    let rows_expr = cluster.len();
    let cols_expr = bound;
    let mut expr_use_vars = Vec::new();

    for e in 0..rows_expr {
        for c in 0..cols_expr {
            let var = new_sat_var!();
            expr_use_vars.push(var);
        }
    }

    let get_expr_uses = |r: usize, c: usize| expr_use_vars[r * cols_expr + c];

    let rows_vars = bound;
    let cols_vars = coeffs_and_vars.len() + bound;

    let mut vars_composition = Vec::new();

    for v in 0..rows_vars {
        for c in 0..cols_vars {
            let var = new_sat_var!();
            vars_composition.push(var);
        }
    }

    let get_v_composition = |r: usize, c: usize| vars_composition[r * cols_vars + c];

    // non_empty
    let mut row_nonempty = Vec::new();

    for v in 0..rows_vars {
        let mut lits = Vec::new();

        for c in 0..cols_vars {
            lits.push(get_v_composition(v, c));
        }

        row_nonempty.push(sat_or!(lits));
    }

    // Empty or formed with exactly 2 variables
    for v in 0..rows_vars {
        // At most 2 variables
        for c in 0..cols_vars {
            let c_used = get_v_composition(v, c);

            for c_next in c + 1..cols_vars {
                let c_next_used = get_v_composition(v, c_next);
                for c_not in c_next + 1..cols_vars {
                    let c_not_used = get_v_composition(v, c_not);
                    solver.add_clause([-c_used, -c_next_used, -c_not_used]);
                }
            }
        }

        // At least 2
        for c in 0..cols_vars {
            let current = get_v_composition(v, c);
            let mut another_used = Vec::new();

            for other_c in 0..cols_vars {
                if other_c != c {
                    another_used.push(get_v_composition(v, other_c));
                }
            }

            let another_used = sat_or!(another_used);
            solver.add_clause([-row_nonempty[v], -current, another_used]);
        }

        // If non empty, it is used by someone
        let mut used_by_another_var = Vec::new();

        for next_var in (v + 1)..rows_vars {
            let uses_v = get_v_composition(next_var, coeffs_and_vars.len() + v);

            used_by_another_var.push(uses_v);
        }

        let mut used_by_final_expr = Vec::new();

        for e in 0..rows_expr {
            let uses_v = get_expr_uses(e, v);
            used_by_final_expr.push(uses_v);
        }

        let mut used_by_someone = used_by_another_var;
        used_by_someone.extend(used_by_final_expr);

        let used_by_someone = sat_or!(used_by_someone);

        solver.add_clause([-row_nonempty[v], used_by_someone]);

        // Cannot exist 2 variables with the same composition
        for next in (v + 1)..rows_vars {
            let mut different = Vec::new();

            for c in 0..cols_vars {
                let comp_v = get_v_composition(v, c);
                let comp_next = get_v_composition(next, c);

                different.push(sat_xor!(comp_v, comp_next));
            }

            let different = sat_or!(different);
            solver.add_clause([-row_nonempty[v], different]);
        }

        // First appear the variables that only use factors.
        let mut uses_another_var = Vec::new();

        for c in coeffs_and_vars.len()..v {
            let comp_v = get_v_composition(v, c);
            uses_another_var.push(comp_v);
        }

        let uses_another_var = sat_or!(uses_another_var);

        for next in (v + 1)..rows_vars {
            let mut next_var_uses_another_var = Vec::new();
            let mut next_is_empty = Vec::new();

            for c in coeffs_and_vars.len()..next {
                let comp_next = get_v_composition(next, c);
                next_var_uses_another_var.push(comp_next);
                next_is_empty.push(-comp_next);
            }

            let next_var_uses_another_var = sat_or!(next_var_uses_another_var);
            let next_is_empty = sat_and!(next_is_empty);

            solver.add_clause([-uses_another_var, next_is_empty, next_var_uses_another_var]);
        }

        // Two terms with the same variables cannot be used in the same variable.
        for first in 0..coeffs_and_vars.len() {
            for second in (first + 1)..coeffs_and_vars.len() {
                if coeffs_and_vars[first].0 == coeffs_and_vars[second].0 {
                    solver
                        .add_clause([-get_v_composition(v, first), -get_v_composition(v, second)]);
                }
            }
        }
    }

    // Empty vars
    let mut empty = Vec::new();

    for v in 0..rows_vars {
        empty.push(-row_nonempty[v]);
    }

    // Ordered by maximum column
    for var in 0..rows_vars.saturating_sub(1) {
        for c in 0..cols_vars {
            let mut clause = Vec::new();
            clause.push(-get_v_composition(var, c));

            for k in c..cols_vars {
                clause.push(get_v_composition(var + 1, k));
            }

            clause.push(empty[var + 1]);
            solver.add_clause(clause);
        }
    }

    // Each new variable can only use previous variables and cannot use itself to create a new variable.
    for v in 0..rows_vars {
        for c in (coeffs_and_vars.len() + v)..cols_vars {
            solver.add_clause([-get_v_composition(v, c)]);
        }
    }

    // Empty vars at the end of the matrix
    for v in 0..rows_vars.saturating_sub(1) {
        solver.add_clause([row_nonempty[v], -row_nonempty[v + 1]]);
    }

    let mut subexpressions_var: Vec<Vec<i32>> = Vec::new();

    for v in 0..rows_vars {
        let mut sub_vars: Vec<i32> = Vec::new();

        for subexpr in 0..coeffs_and_vars.len() {
            let mut contains_terms = Vec::new();

            contains_terms.push(get_v_composition(v, subexpr));

            for prev_v in 0..v {
                let uses_prev = get_v_composition(v, coeffs_and_vars.len() + prev_v);
                let prev_contains = subexpressions_var[prev_v][subexpr];
                let uses_subexpr_through_prev = sat_and!(vec![uses_prev, prev_contains]);

                contains_terms.push(uses_subexpr_through_prev);
            }

            let contains_subexpr = sat_or!(contains_terms);

            sub_vars.push(contains_subexpr);
        }

        subexpressions_var.push(sub_vars);
    }

    for e in 0..rows_expr {
        for subexpr in 0..coeffs_and_vars.len() {
            let mut used_terms = Vec::new();

            for v in 0..rows_vars {
                let used_by_expr = get_expr_uses(e, v);
                let contains_subexpr = subexpressions_var[v][subexpr];

                let used = sat_and!(vec![used_by_expr, contains_subexpr]);

                used_terms.push(used);
            }

            let used = sat_or!(used_terms);

            if vars_per_expression[e][subexpr] {
                solver.add_clause([used]);
            } else {
                solver.add_clause([-used]);
            }
        }
    }

    // Each expression at the end just has 1 variable
    for e in 0..rows_expr {
        for c in 0..cols_expr {
            let used = get_expr_uses(e, c);

            for next in c + 1..cols_expr {
                solver.add_clause([-used, -get_expr_uses(e, next)]);
            }
        }
    }

    // An expression just uses non-empty variables.
    for e in 0..rows_expr {
        for v in 0..rows_vars {
            let expr_uses_aux = get_expr_uses(e, v);
            solver.add_clause([-expr_uses_aux, row_nonempty[v]]);
        }
    }

    let mut model_variables = Vec::new();
    model_variables.extend(vars_composition.iter().copied());
    model_variables.extend(expr_use_vars.iter().copied());
    model_variables.extend(row_nonempty.iter().copied());

    for e in 0..rows_expr {
        for v in 0..rows_vars {
            model_variables.push(get_expr_uses(e, v));
        }
    }

    for v in 0..rows_vars {
        for curr in 0..rows_vars {
            if curr < v {
                model_variables.push(get_v_composition(v, coeffs_and_vars.len() + curr));
            }
        }
    }

    let mut best_k = bound;
    let mut best_model: Option<std::collections::HashMap<i32, bool>> = None;

    // Incremental minimization of auxiliary variables.
    if bound > 1 {
        for k in (0..bound).rev() {
            let mut assumptions = Vec::new();

            for v in 0..k {
                assumptions.push(row_nonempty[v]);
            }

            for v in k..rows_vars {
                assumptions.push(-row_nonempty[v]);
            }

            match solver.solve_with(assumptions) {
                Some(true) => {
                    println!("[Cadical] Cluster {} -> SAT with k = {}", cluster_id, k);
                    best_k = k;
                    best_model = Some(
                        model_variables
                            .iter()
                            .map(|&variable| (variable, solver.value(variable).unwrap_or(false)))
                            .collect(),
                    );
                }

                Some(false) => {
                    println!("Variable optimization: UNSAT with k = {}", k);
                    break;
                }

                None => {
                    println!("Variable optimization: UNKNOWN with k = {}", k);
                    if timed_out.load(Ordering::Relaxed) {
                        println!(
                            "[Cadical] Cluster {} -> Timeout reached; applying the greedy solution",
                            cluster_id
                        );
                        best_k = bound;
                        best_model = None;
                    }
                    break;
                }
            }
        }
    }

    if best_k < bound {
        let model = best_model.as_ref().expect("a SAT solution must include its model");
        let is_selected = |variable: i32| model.get(&variable).copied().unwrap_or(false);

        let created_variables = (0..rows_vars)
            .filter(|v| (0..cols_vars).any(|c| is_selected(vars_composition[*v * cols_vars + c])))
            .count();

        let mut model_aux_signals = vec![None; rows_vars];

        for v in 0..rows_vars {
            let selected_sources: Vec<usize> = (0..cols_vars)
                .filter(|c| is_selected(vars_composition[v * cols_vars + *c]))
                .collect();

            if selected_sources.is_empty() {
                continue;
            }

            assert_eq!(
                selected_sources.len(),
                2,
                "An auxiliary variable must use exactly two sources"
            );

            let source = |column: usize, model_aux_signals: &[Option<usize>]| {
                if column < coeffs_and_vars.len() {
                    (coeffs_and_vars[column].0, coeffs_and_vars[column].1.clone())
                } else {
                    let previous_aux = column - coeffs_and_vars.len();

                    (model_aux_signals[previous_aux].unwrap(), BigInt::from(1))
                }
            };

            let (signal_a, coeff_a) = source(selected_sources[0], &model_aux_signals);
            let (signal_b, coeff_b) = source(selected_sources[1], &model_aux_signals);
            let pair = (signal_a, signal_b, coeff_a, coeff_b);

            let is_new_auxiliary = !aux_signals.contains_key(&pair);

            let (auxiliary, _) = apply_pair_to_cluster(
                storage,
                cluster,
                expression,
                pair,
                aux_signals,
                next_aux,
                non_linear_map,
                field,
            );

            if is_new_auxiliary {
                let definition_id = storage
                    .get_ids()
                    .last()
                    .copied()
                    .expect("new auxiliary must have a defining constraint");

                auxiliary_constraint_ids.insert(auxiliary, definition_id);
            }

            model_aux_signals[v] = Some(auxiliary);
        }

        if created_variables > 0 {
            println!("New constraints:");

            let mut introduced = 0;

            for v in 0..created_variables {
                let mut terms = Vec::new();

                for c in 0..cols_vars {
                    if !is_selected(vars_composition[v * cols_vars + c]) {
                        continue;
                    }

                    if c < coeffs_and_vars.len() {
                        let (signal, coefficient) = &coeffs_and_vars[c];
                        terms.push(format!("{} * x{}", coefficient, signal));
                    } else {
                        let previous_aux = c - coeffs_and_vars.len();
                        terms.push(format!("x{}", model_aux_signals[previous_aux].unwrap()));
                    }
                }

                if !terms.is_empty() {
                    let auxiliary = model_aux_signals[v].unwrap();
                    println!("  x{} = {}", auxiliary, terms.join(" + "));
                    introduced += 1;
                }
            }

            println!("Introduced variables ({}):", introduced);

            for v in 0..created_variables {
                println!("  x{}", model_aux_signals[v].unwrap());
            }

            println!("Transformed expressions:");

            for e in 0..rows_expr {
                let expression_id = cluster[e];
                let mut terms = Vec::new();

                if let Some(constant) = expression[expression_id].1.get(&0) {
                    if constant != &BigInt::from(0) {
                        terms.push(constant.to_string());
                    }
                }

                for v in 0..rows_vars {
                    if is_selected(expr_use_vars[e * cols_expr + v]) {
                        terms.push(format!("x{}", model_aux_signals[v].unwrap()));
                    }
                }

                println!("  expression {}: {}", expression_id, terms.join(" + "));
            }
        }
    } else {
        println!(
            "[Cadical] Cluster {} -> No solution better than the greedy k = {}; applying greedy solution",
            cluster_id,
            bound
        );

        let mut greedy_expressions: Vec<(usize, BTreeMap<usize, BigInt>, usize)> =
            cluster.iter().map(|&expression_id| expression[expression_id].clone()).collect();
        let local_cluster: Vec<usize> = (0..greedy_expressions.len()).collect();
        let mut simulated_auxiliaries = BTreeMap::new();

        for (simulated_pair, simulated_auxiliary) in greedy_solution {
            let mut signal_a =
                simulated_auxiliaries.get(&simulated_pair.0).copied().unwrap_or(simulated_pair.0);
            let mut signal_b =
                simulated_auxiliaries.get(&simulated_pair.1).copied().unwrap_or(simulated_pair.1);
            let mut coeff_a = simulated_pair.2.clone();
            let mut coeff_b = simulated_pair.3.clone();

            if signal_a > signal_b {
                std::mem::swap(&mut signal_a, &mut signal_b);
                std::mem::swap(&mut coeff_a, &mut coeff_b);
            }

            let pair = (signal_a, signal_b, coeff_a, coeff_b);
            let is_new_auxiliary = !aux_signals.contains_key(&pair);
            let (auxiliary, modified_constraint_ids) = apply_pair_to_cluster(
                storage,
                &local_cluster,
                &greedy_expressions,
                pair.clone(),
                aux_signals,
                next_aux,
                non_linear_map,
                field,
            );

            assert!(
                !modified_constraint_ids.is_empty(),
                "Greedy pair must modify at least one constraint"
            );
            simulated_auxiliaries.insert(simulated_auxiliary, auxiliary);

            if is_new_auxiliary {
                if let Some(definition_id) = storage.get_ids().last().copied() {
                    auxiliary_constraint_ids.insert(auxiliary, definition_id);
                }
            }

            for (_, reconstructed_expression, _) in &mut greedy_expressions {
                replace_pair_in_expression(reconstructed_expression, &pair, auxiliary, field);
            }
        }
    }
}

// fn variables_optimization_cadical(
//     storage: &mut ConstraintStorage,
//     expression: &[(usize, BTreeMap<usize, BigInt>, usize)],
//     cluster: &[usize],
//     aux_signals: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>,
//     next_aux: &mut usize,
//     non_linear_map: &mut SignalToConstraints,
//     field: &BigInt,
//     cluster_id: usize,
//     auxiliary_constraint_ids: &mut BTreeMap<usize, usize>,
//     cadical_output: &mut dyn IoWrite,
//     greedy_solution: Vec<((usize, usize, BigInt, BigInt), usize)>
// ) {

//     let solved = solve_cluster_cadical(expression, cluster, field, cluster_id, greedy_solution);

//     cadical_output
//         .write_all(solved.log.as_bytes())
//         .expect("Failed to write CaDiCaL SAT log to output");
//     // apply_cluster_solution(
//     //     storage,
//     //     expression,
//     //     cluster,
//     //     aux_signals,
//     //     next_aux,
//     //     non_linear_map,
//     //     field,
//     //     cluster_id,
//     //     auxiliary_constraint_ids,
//     //     cadical_output,
//     //     solved.solution,
//     // );
// }

const SAT_PROGRESS_MIN_CLUSTER_SIZE: usize = 10;
const SAT_PARALLEL_MIN_BOUND: usize = 15;

fn sat_worker_threads() -> usize {
    std::env::var("CIRCOM_SAT_THREADS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&threads| threads > 0)
        .unwrap_or_else(num_cpus::get)
}

fn solve_cadical_parallel<F>(
    expressions: &Arc<Vec<(usize, BTreeMap<usize, BigInt>, usize)>>,
    clusters: &Arc<Vec<Vec<usize>>>,
    field: &BigInt,
    mut process_result: F,
) where
    F: FnMut(usize, SolvedCluster),
{
    use std::sync::mpsc;
    use threadpool::ThreadPool;

    let field = Arc::new(field.clone());
    let threads = sat_worker_threads();

    // let mut large_clusters = Vec::new();
    // let mut small_clusters = Vec::new();
    let mut unprocessed_clusters = Vec::new();

    // println!("Calculating greedy bounds for cluster classification...");

    for (id, cluster) in clusters.iter().enumerate() {
        let greedy_solution = greedy_variables_upper_bound(expressions, cluster, &field);

        if cluster.len() == 1 {
            // If the cluster has only one expression, we can skip SAT solving and directly apply the greedy solution.
            let solved = SolvedCluster {
                solution: ClusterSolution::Greedy {
                    bound: greedy_solution.len(),
                    solution: greedy_solution.clone(),
                },
                log: String::new(),
            };
            process_result(id, solved);
            continue;
        }

        let bound = greedy_solution.len();
        let num_expressions = cluster.len();

        // let is_large = num_expressions >= SAT_PROGRESS_MIN_CLUSTER_SIZE || bound >= SAT_PARALLEL_MIN_BOUND;

        // println!(
        //     "Cluster {}: {} expressions, greedy bound = {} -> {}",
        //     id,
        //     num_expressions,
        //     bound,
        //     if is_large { "PARALLEL" } else { "SEQUENTIAL" }
        // );

        // let entry = (id, greedy_solution);

        // if is_large {
        //     large_clusters.push(entry);
        // } else {
        //     small_clusters.push(entry);
        // }
        unprocessed_clusters.push((id, greedy_solution));
    }

    // large_clusters.
    unprocessed_clusters.sort_by_key(|(id, greedy)| {
        std::cmp::Reverse(std::cmp::max(clusters[*id].len(), greedy.len()))
    });

    // println!(
    //     "CaDiCaL: {} large clusters (parallel), {} small clusters (sequential), {} threads",
    //     large_clusters.len(),
    //     small_clusters.len(),
    //     threads
    // );

    // First big clusters in parallel
    // if !large_clusters.is_empty() {
    let (cluster_tx, solved_rx) = mpsc::sync_channel(threads);
    let pool = ThreadPool::new(threads);

    for (id, greedy_solution) in unprocessed_clusters {
        let cluster_tx = cluster_tx.clone();
        let expressions = Arc::clone(expressions);
        let clusters = Arc::clone(clusters);
        let field = Arc::clone(&field);

        let job = move || {
            let num_expressions = clusters[id].len();
            let bound = greedy_solution.len();
            let started = std::time::Instant::now();

            println!(
                "Starting CaDiCaL cluster {} ({} expressions, bound = {})",
                id, num_expressions, bound
            );

            let solved =
                solve_cluster_cadical(&expressions, &clusters[id], &field, id, greedy_solution);

            println!(
                "Finished CaDiCaL cluster {} ({} expressions, bound = {}) in {:.2?}",
                id,
                num_expressions,
                bound,
                started.elapsed()
            );

            cluster_tx.send((id, solved)).unwrap();
        };

        ThreadPool::execute(&pool, job);
    }

    drop(cluster_tx);

    // Consume results as they finish
    for (id, solved) in solved_rx {
        process_result(id, solved);
    }

    ThreadPool::join(&pool);

    assert_eq!(
        ThreadPool::panic_count(&pool),
        0,
        "A CaDiCaL cluster job panicked; see the panic message above"
    );

    // println!("All large clusters finished");
    // }

    // Then small clusters sequentially
    // println!(
    //     "Starting {} small clusters sequentially",
    //     small_clusters.len()
    // );

    // for (id, greedy_solution) in small_clusters {
    //     let num_expressions = clusters[id].len();
    //     let bound = greedy_solution.len();
    //     let started = std::time::Instant::now();

    //     println!(
    //         "Starting small cluster {} ({} expressions, bound = {})",
    //         id, num_expressions, bound
    //     );

    //     let solved = solve_cluster_cadical(
    //         expressions,
    //         &clusters[id],
    //         &field,
    //         id,
    //         greedy_solution,
    //     );

    //     process_result(id, solved);

    //     println!(
    //         "Finished small cluster {} in {:.2?}",
    //         id,
    //         started.elapsed()
    //     );
    // }

    println!("All CaDiCaL clusters finished");
}

fn apply_naive_plonk(
    storage: &mut ConstraintStorage,
    auxiliary_signals: &mut BTreeMap<(usize, usize, BigInt, BigInt), usize>,
    max_signal: &mut usize,
    non_linear_map: &mut SignalToConstraints,
    field: &BigInt,
    with_reuse: bool,
) {
    let mut pending_ids: Vec<usize> = storage
        .get_ids()
        .into_iter()
        .filter(|&id| !storage.read_constraint(id).unwrap().is_plonk())
        .collect();

    while let Some(constraint_id) = pending_ids.pop() {
        loop {
            let constraint = storage.read_constraint(constraint_id).unwrap();
            if constraint.is_plonk() {
                break;
            }

            let (expressions, _) = constraint.vars_to_solve_plonk_with_total();
            let mut selected_pair = None;

            for (expr, _) in expressions {
                let expr_btree: BTreeMap<usize, BigInt> =
                    expr.iter().map(|(signal, coeff)| (*signal, coeff.clone())).collect();
                let pairs = get_expression_pairs(&expr_btree, field);
                if let Some(first_pair) = pairs.into_iter().next() {
                    selected_pair = Some(first_pair);
                    break;
                }
            }

            let Some(pair) = selected_pair else {
                break;
            };

            if with_reuse {
                // Reutiliza auxiliary_signals y sustituye en TODAS las constraints
                let all_ids = storage.get_ids();
                let mut expressions_snapshot = Vec::new();
                for id in all_ids {
                    let c = storage.read_constraint(id).unwrap();
                    if !c.is_plonk() {
                        expressions_snapshot.push((id, BTreeMap::new(), 0));
                    }
                }
                let cluster_indices: Vec<usize> = (0..expressions_snapshot.len()).collect();
                let (_, modified_ids) = apply_pair_to_cluster(
                    storage,
                    &cluster_indices,
                    &expressions_snapshot,
                    pair,
                    auxiliary_signals,
                    max_signal,
                    non_linear_map,
                    field,
                );
                if modified_ids.is_empty() {
                    break;
                }
            } else {
                // Sin reutilización: crea siempre una variable auxiliar nueva solo para esta constraint
                let aux = *max_signal;
                let mut c = storage.read_constraint(constraint_id).unwrap();
                if c.replace_pair_with_auxiliary(pair.0, &pair.2, pair.1, &pair.3, aux, field) {
                    c.normalize_constraint(field);
                    storage.replace(constraint_id, c);

                    let aux_constraint = create_aux_constraint(aux, &pair, field);
                    let aux_id = storage.add_constraint(aux_constraint);
                    non_linear_map.entry(aux).or_insert_with(LinkedList::new).push_back(aux_id);
                    *max_signal += 1;
                } else {
                    break;
                }
            }
        }
    }
}

// fn export_expr_clusters_json(
//     path: &str,
//     expressions: &[(usize, BTreeMap<usize, BigInt>, usize)],
//     clusters: &[Vec<usize>],
// ) -> std::io::Result<()> {
//     let constant = C::constant_coefficient();

//     let mut all_variables = BTreeSet::new();
//     let mut all_constraints = BTreeSet::new();

//     let mut total_terms = 0usize;
//     let mut max_cluster_size = 0usize;
//     let mut min_cluster_size = usize::MAX;

//     // First pass: global statistics
//     for cluster in clusters {
//         max_cluster_size = max_cluster_size.max(cluster.len());
//         min_cluster_size = min_cluster_size.min(cluster.len());

//         for &expression_id in cluster {
//             let (constraint_id, expression, _) = &expressions[expression_id];

//             all_constraints.insert(*constraint_id);

//             for (signal, coeff) in expression {
//                 if *signal != constant && coeff != &BigInt::from(0) {
//                     all_variables.insert(*signal);
//                     total_terms += 1;
//                 }
//             }
//         }
//     }

//     let num_expressions = expressions.len();

//     let mut json = String::new();

//     // Global metadata
//     writeln!(&mut json, "{{").unwrap();
//     writeln!(&mut json, "  \"metadata\": {{").unwrap();
//     writeln!(&mut json, "    \"number_of_clusters\": {},", clusters.len()).unwrap();
//     writeln!(&mut json, "    \"number_of_expressions\": {},", num_expressions).unwrap();
//     writeln!(&mut json, "    \"number_of_constraints\": {},", all_constraints.len()).unwrap();
//     writeln!(&mut json, "    \"number_of_distinct_variables\": {},", all_variables.len()).unwrap();
//     writeln!(&mut json, "    \"total_terms\": {},", total_terms).unwrap();
//     writeln!(
//         &mut json,
//         "    \"min_cluster_size\": {},",
//         if clusters.is_empty() { 0 } else { min_cluster_size }
//     )
//     .unwrap();
//     writeln!(&mut json, "    \"max_cluster_size\": {}", max_cluster_size).unwrap();
//     writeln!(&mut json, "  }},").unwrap();

//     writeln!(&mut json, "  \"clusters\": [").unwrap();

//     // Each cluster
//     for (cluster_id, cluster) in clusters.iter().enumerate() {
//         let mut cluster_variables = BTreeSet::new();
//         let mut cluster_constraints = BTreeSet::new();
//         let mut cluster_total_terms = 0usize;

//         for &expression_id in cluster {
//             let (constraint_id, expression, _) = &expressions[expression_id];

//             cluster_constraints.insert(*constraint_id);

//             for (signal, coeff) in expression {
//                 if *signal != constant && coeff != &BigInt::from(0) {
//                     cluster_variables.insert(*signal);
//                     cluster_total_terms += 1;
//                 }
//             }
//         }

//         writeln!(&mut json, "    {{").unwrap();
//         writeln!(&mut json, "      \"cluster_id\": {},", cluster_id).unwrap();
//         writeln!(&mut json, "      \"number_of_expressions\": {},", cluster.len()).unwrap();
//         writeln!(&mut json, "      \"number_of_constraints\": {},", cluster_constraints.len())
//             .unwrap();
//         writeln!(&mut json, "      \"number_of_distinct_variables\": {},", cluster_variables.len())
//             .unwrap();
//         writeln!(&mut json, "      \"total_terms\": {},", cluster_total_terms).unwrap();

//         // Constraint identifiers
//         write!(&mut json, "      \"constraint_ids\": [").unwrap();

//         for (i, id) in cluster_constraints.iter().enumerate() {
//             if i > 0 {
//                 write!(&mut json, ", ").unwrap();
//             }
//             write!(&mut json, "{}", id).unwrap();
//         }

//         writeln!(&mut json, "],").unwrap();

//         // Variables used by this cluster
//         write!(&mut json, "      \"variables\": [").unwrap();

//         for (i, signal) in cluster_variables.iter().enumerate() {
//             if i > 0 {
//                 write!(&mut json, ", ").unwrap();
//             }
//             write!(&mut json, "{}", signal).unwrap();
//         }

//         writeln!(&mut json, "],").unwrap();

//         // Expressions
//         writeln!(&mut json, "      \"expressions\": [").unwrap();

//         for (position, &expression_id) in cluster.iter().enumerate() {
//             let (constraint_id, expression, required_aux) = &expressions[expression_id];

//             let mut terms: Vec<(usize, BigInt)> = expression
//                 .iter()
//                 .filter(|(signal, coeff)| **signal != constant && **coeff != BigInt::from(0))
//                 .map(|(signal, coeff)| (*signal, coeff.clone()))
//                 .collect();

//             terms.sort_by_key(|(signal, _)| *signal);

//             writeln!(&mut json, "        {{").unwrap();
//             writeln!(&mut json, "          \"expression_id\": {},", expression_id).unwrap();
//             writeln!(&mut json, "          \"constraint_id\": {},", constraint_id).unwrap();
//             writeln!(&mut json, "          \"number_of_variables\": {},", terms.len()).unwrap();
//             writeln!(&mut json, "          \"required_auxiliary_variables\": {},", required_aux)
//                 .unwrap();

//             writeln!(&mut json, "          \"terms\": [").unwrap();

//             for (term_position, (signal, coeff)) in terms.iter().enumerate() {
//                 writeln!(&mut json, "            {{").unwrap();
//                 writeln!(&mut json, "              \"signal\": {},", signal).unwrap();
//                 writeln!(&mut json, "              \"coefficient\": \"{}\"", coeff).unwrap();

//                 if term_position + 1 == terms.len() {
//                     writeln!(&mut json, "            }}").unwrap();
//                 } else {
//                     writeln!(&mut json, "            }},").unwrap();
//                 }
//             }

//             writeln!(&mut json, "          ]").unwrap();

//             if position + 1 == cluster.len() {
//                 writeln!(&mut json, "        }}").unwrap();
//             } else {
//                 writeln!(&mut json, "        }},").unwrap();
//             }
//         }

//         writeln!(&mut json, "      ]").unwrap();

//         if cluster_id + 1 == clusters.len() {
//             writeln!(&mut json, "    }}").unwrap();
//         } else {
//             writeln!(&mut json, "    }},").unwrap();
//         }
//     }

//     writeln!(&mut json, "  ]").unwrap();
//     writeln!(&mut json, "}}").unwrap();

//     fs::write(path, json)
// }

fn rebuild_witness(
    max_signal: usize,
    deleted: &mut HashSet<usize>,
    forbidden: &HashSet<usize>,
    non_linear_map: SignalToConstraints,
    remove_unused: bool,
) -> SignalMap {
    let mut map = SignalMap::with_capacity(max_signal);
    let mut free = LinkedList::new();
    for signal in 0..max_signal {
        if deleted.contains(&signal) {
            free.push_back(signal);
        } else if remove_unused
            && !forbidden.contains(&signal)
            && !non_linear_map.contains_key(&signal)
        {
            deleted.insert(signal);
            free.push_back(signal);
        } else if let Some(new_pos) = free.pop_front() {
            map.insert(signal, new_pos);
            free.push_back(signal);
        } else {
            map.insert(signal, signal);
        }
    }
    map
}

fn eq_cluster_simplification(
    mut cluster: Cluster,
    forbidden: &HashSet<usize>,
    field: &BigInt,
) -> (LinkedList<S>, LinkedList<C>) {
    if Cluster::size(&cluster) == 1 {
        let mut substitutions = LinkedList::new();
        let mut constraints = LinkedList::new();
        let constraint = LinkedList::pop_back(&mut cluster.constraints).unwrap();
        let signals: Vec<_> = C::take_cloned_signals_ordered(&constraint).iter().cloned().collect();
        let s_0 = signals[0];
        let s_1 = signals[1];
        if HashSet::contains(forbidden, &s_0) && HashSet::contains(forbidden, &s_1) {
            LinkedList::push_back(&mut constraints, constraint);
        } else if HashSet::contains(forbidden, &s_0) {
            LinkedList::push_back(
                &mut substitutions,
                S::new(s_1, A::Signal { symbol: s_0 }).unwrap(),
            );
        } else if HashSet::contains(forbidden, &s_1) {
            LinkedList::push_back(
                &mut substitutions,
                S::new(s_0, A::Signal { symbol: s_1 }).unwrap(),
            );
        } else {
            let (l, r) = if s_0 > s_1 { (s_0, s_1) } else { (s_1, s_0) };
            LinkedList::push_back(&mut substitutions, S::new(l, A::Signal { symbol: r }).unwrap());
        }
        (substitutions, constraints)
    } else {
        let mut cons = LinkedList::new();
        let mut subs = LinkedList::new();
        let (mut remains, mut min_remains) = (BTreeSet::new(), None);
        let (mut remove, mut min_remove) = (HashSet::new(), None);
        for c in cluster.constraints {
            for signal in C::take_cloned_signals_ordered(&c) {
                if HashSet::contains(&forbidden, &signal) {
                    BTreeSet::insert(&mut remains, signal);
                    min_remains = Some(min_remains.map_or(signal, |s| std::cmp::min(s, signal)));
                } else {
                    min_remove = Some(min_remove.map_or(signal, |s| std::cmp::min(s, signal)));
                    HashSet::insert(&mut remove, signal);
                }
            }
        }

        let rh_signal = if let Some(signal) = min_remains {
            BTreeSet::remove(&mut remains, &signal);
            signal
        } else {
            let signal = min_remove.unwrap();
            HashSet::remove(&mut remove, &signal);
            signal
        };

        for signal in remains {
            let l = A::Signal { symbol: signal };
            let r = A::Signal { symbol: rh_signal };
            let expr = A::sub(&l, &r, field);
            let c = A::transform_expression_to_constraint_form(expr, field).unwrap();
            LinkedList::push_back(&mut cons, c);
        }

        for signal in remove {
            let sub = S::new(signal, A::Signal { symbol: rh_signal }).unwrap();
            LinkedList::push_back(&mut subs, sub);
        }

        (subs, cons)
    }
}

fn eq_simplification(
    equalities: LinkedList<C>,
    forbidden: Arc<HashSet<usize>>,
    no_vars: usize,
    field: &BigInt,
    substitution_log: &mut Option<SubstitutionJSON>,
) -> (LinkedList<S>, LinkedList<C>) {
    use std::sync::mpsc;
    use threadpool::ThreadPool;
    let field = Arc::new(field.clone());
    let mut constraints = LinkedList::new();
    let mut substitutions = LinkedList::new();
    let clusters = build_clusters(equalities, no_vars);
    let (cluster_tx, simplified_rx) = mpsc::channel();
    let pool = ThreadPool::new(num_cpus::get());
    let no_clusters = Vec::len(&clusters);
    // println!("Clusters: {}", no_clusters);
    let mut single_clusters = 0;
    let mut id = 0;
    let mut aux_constraints = vec![LinkedList::new(); clusters.len()];
    for cluster in clusters {
        if Cluster::size(&cluster) == 1 {
            let (mut subs, cons) = eq_cluster_simplification(cluster, &forbidden, &field);
            aux_constraints[id] = cons;
            LinkedList::append(&mut substitutions, &mut subs);
            single_clusters += 1;
        } else {
            let cluster_tx = cluster_tx.clone();
            let forbidden = Arc::clone(&forbidden);
            let field = Arc::clone(&field);
            let job = move || {
                //println!("Cluster: {}", id);
                let result = eq_cluster_simplification(cluster, &forbidden, &field);
                //println!("End of cluster: {}", id);
                cluster_tx.send((id, result)).unwrap();
            };
            ThreadPool::execute(&pool, job);
        }
        let _ = id;
        id += 1;
    }
    // println!("{} clusters were of size 1", single_clusters);
    ThreadPool::join(&pool);
    for _ in 0..(no_clusters - single_clusters) {
        let (id, (mut subs, cons)) = simplified_rx.recv().unwrap();
        aux_constraints[id] = cons;
        LinkedList::append(&mut substitutions, &mut subs);
    }
    for id in 0..no_clusters {
        LinkedList::append(&mut constraints, &mut aux_constraints[id]);
    }
    log_substitutions(&substitutions, substitution_log);
    (substitutions, constraints)
}

fn constant_eq_simplification(
    c_eq: LinkedList<C>,
    forbidden: &HashSet<usize>,
    field: &BigInt,
    substitution_log: &mut Option<SubstitutionJSON>,
) -> (LinkedList<S>, LinkedList<C>) {
    let mut cons = LinkedList::new();
    let mut subs = LinkedList::new();
    for constraint in c_eq {
        let mut signals: Vec<_> =
            C::take_cloned_signals_ordered(&constraint).iter().cloned().collect();
        let signal = signals.pop().unwrap();
        if HashSet::contains(&forbidden, &signal) {
            LinkedList::push_back(&mut cons, constraint);
        } else {
            let sub = C::clear_signal_from_linear(constraint, &signal, field);
            LinkedList::push_back(&mut subs, sub);
        }
    }
    log_substitutions(&subs, substitution_log);
    (subs, cons)
}

fn linear_simplification(
    log: &mut Option<SubstitutionJSON>,
    linear: LinkedList<C>,
    forbidden: Arc<HashSet<usize>>,
    no_labels: usize,
    field: &BigInt,
    use_old_heuristics: bool,
) -> (LinkedList<S>, LinkedList<C>) {
    use circom_algebra::simplification_utils::full_simplification;
    use circom_algebra::simplification_utils::Config;
    use std::sync::mpsc;
    use threadpool::ThreadPool;

    // println!("Cluster simplification");
    let mut cons = LinkedList::new();
    let mut substitutions = LinkedList::new();
    let clusters = build_clusters(linear, no_labels);
    let (cluster_tx, simplified_rx) = mpsc::channel();
    let pool = ThreadPool::new(num_cpus::get());
    let no_clusters = Vec::len(&clusters);
    // println!("Clusters: {}", no_clusters);
    let mut id = 0;
    for cluster in clusters {
        let cluster_tx = cluster_tx.clone();
        let config = Config {
            field: field.clone(),
            constraints: cluster.constraints,
            forbidden: Arc::clone(&forbidden),
            num_signals: cluster.num_signals,
            use_old_heuristics,
        };
        let job = move || {
            // println!("cluster: {}", id);
            let result = full_simplification(config);
            // println!("End of cluster: {}", id);
            cluster_tx.send(result).unwrap();
        };
        ThreadPool::execute(&pool, job);
        let _ = id;
        id += 1;
    }
    ThreadPool::join(&pool);

    for _ in 0..no_clusters {
        let mut result = simplified_rx.recv().unwrap();
        log_substitutions(&result.substitutions, log);
        LinkedList::append(&mut cons, &mut result.constraints);
        LinkedList::append(&mut substitutions, &mut result.substitutions);
    }
    (substitutions, cons)
}

type SignalToConstraints = HashMap<usize, LinkedList<usize>>;
fn build_non_linear_signal_map(non_linear: &ConstraintStorage) -> SignalToConstraints {
    let mut map = SignalToConstraints::new();
    for c_id in non_linear.get_ids() {
        let constraint = non_linear.read_constraint(c_id).unwrap();
        for signal in C::take_cloned_signals(&constraint) {
            if let Some(list) = map.get_mut(&signal) {
                list.push_back(c_id);
            } else {
                let mut new = LinkedList::new();
                new.push_back(c_id);
                map.insert(signal, new);
            }
        }
    }
    map
}

fn apply_substitution_to_map(
    storage: &mut ConstraintStorage,
    map: &mut SignalToConstraints,
    substitutions: &LinkedList<S>,
    field: &BigInt,
) -> LinkedList<C> {
    fn constraint_processing(
        storage: &mut ConstraintStorage,
        map: &mut SignalToConstraints,
        c_ids: &LinkedList<usize>,
        substitution: &S,
        field: &BigInt,
    ) -> LinkedList<usize> {
        let mut linear = LinkedList::new();
        let signals: LinkedList<_> = substitution.to().keys().cloned().collect();
        for c_id in c_ids {
            let c_id = *c_id;
            let mut constraint = storage.read_constraint(c_id).unwrap();
            C::apply_substitution(&mut constraint, substitution, field);
            C::fix_constraint(&mut constraint, field);
            if C::is_linear(&constraint) {
                linear.push_back(c_id);
            }
            storage.replace(c_id, constraint);
            for signal in &signals {
                if let Some(list) = map.get_mut(&signal) {
                    list.push_back(c_id);
                } else {
                    let mut new = LinkedList::new();
                    new.push_back(c_id);
                    map.insert(*signal, new);
                }
            }
        }
        linear
    }

    let mut linear_id = LinkedList::new();
    for substitution in substitutions {
        if let Some(c_ids) = map.get(substitution.from()).cloned() {
            let mut new_linear = constraint_processing(storage, map, &c_ids, substitution, field);
            linear_id.append(&mut new_linear);
        }
    }
    let mut linear = LinkedList::new();
    for c_id in linear_id {
        let constraint = storage.read_constraint(c_id).unwrap();
        linear.push_back(constraint);
        storage.replace(c_id, C::empty());
    }
    linear
}

fn build_relevant_set(
    mut iter: EncodingIterator,
    relevant: &mut HashSet<usize>,
    renames: &SEncoded,
    deletes: &SEncoded,
) {
    fn unwrapped_signal(map: &SEncoded, signal: usize) -> Option<usize> {
        let f = |e: &A| {
            if let A::Signal { symbol } = e {
                Some(*symbol)
            } else {
                None
            }
        };
        SEncoded::get(map, &signal).map_or(None, f)
    }

    let (_, non_linear) = EncodingIterator::take(&mut iter);
    for c in non_linear {
        for signal in C::take_cloned_signals(&c) {
            let signal = unwrapped_signal(renames, signal).unwrap_or(signal);
            if !SEncoded::contains_key(deletes, &signal) {
                HashSet::insert(relevant, signal);
            }
        }
    }

    for edge in EncodingIterator::edges(&iter) {
        let next = EncodingIterator::next(&iter, edge);
        build_relevant_set(next, relevant, renames, deletes)
    }
}

fn remove_not_relevant(substitutions: &mut SEncoded, relevant: &HashSet<usize>) {
    let signals: Vec<_> = substitutions.keys().cloned().collect();
    for signal in signals {
        if !HashSet::contains(&relevant, &signal) {
            SEncoded::remove(substitutions, &signal);
        }
    }
}

// returns the constraints, the assignment of the witness and the number of inputs in the witness
pub fn simplification(smp: &mut Simplifier) -> (ConstraintStorage, SignalMap, usize) {
    use super::non_linear_utils::obtain_and_simplify_non_linear;
    use circom_algebra::simplification_utils::build_encoded_fast_substitutions;
    use circom_algebra::simplification_utils::fast_encoded_constraint_substitution;
    use std::time::SystemTime;

    let mut substitution_log = if smp.port_substitution {
        Some(SubstitutionJSON::new(&smp.json_substitutions).unwrap())
    } else {
        None
    };
    let apply_linear = !smp.flag_s && !smp.plonk_simplification;
    let use_old_heuristics = smp.flag_old_heuristics;
    let field = smp.field.clone();
    let forbidden = Arc::new(std::mem::replace(&mut smp.forbidden, HashSet::with_capacity(0)));
    let no_labels = Simplifier::no_labels(smp);
    let equalities = std::mem::replace(&mut smp.equalities, LinkedList::new());
    let mut max_signal = smp.max_signal;
    let mut cons_equalities = std::mem::replace(&mut smp.cons_equalities, LinkedList::new());
    let mut linear = std::mem::replace(&mut smp.linear, LinkedList::new());
    let mut deleted = HashSet::new();
    let mut lconst = LinkedList::new();
    let mut no_rounds = smp.no_rounds;
    let remove_unused = true;

    let relevant_signals = {
        // println!("Creating first relevant set");
        let now = SystemTime::now();
        let mut relevant = HashSet::new();
        let iter = EncodingIterator::new(&smp.dag_encoding);
        let s_sub = HashMap::with_capacity(0);
        let c_sub = HashMap::with_capacity(0);
        build_relevant_set(iter, &mut relevant, &s_sub, &c_sub);
        let _dur = now.elapsed().unwrap().as_millis();
        // println!("First relevant set created: {} ms", dur);
        relevant
    };

    let single_substitutions = {
        // println!("Start of single assignment simplification");
        let now = SystemTime::now();
        let (subs, mut cons) = eq_simplification(
            equalities,
            Arc::clone(&forbidden),
            no_labels,
            &field,
            &mut substitution_log,
        );

        LinkedList::append(&mut lconst, &mut cons);
        let mut substitutions = build_encoded_fast_substitutions(subs);
        for constraint in &mut linear {
            if fast_encoded_constraint_substitution(constraint, &substitutions, &field) {
                C::fix_constraint(constraint, &field);
            }
        }
        for constraint in &mut cons_equalities {
            if fast_encoded_constraint_substitution(constraint, &substitutions, &field) {
                C::fix_constraint(constraint, &field);
            }
        }
        for signal in substitutions.keys().cloned() {
            deleted.insert(signal);
        }
        remove_not_relevant(&mut substitutions, &relevant_signals);
        let _dur = now.elapsed().unwrap().as_millis();
        // println!("End of single assignment simplification: {} ms", dur);
        substitutions
    };

    let cons_substitutions = {
        // println!("Start of constant assignment simplification");
        let now = SystemTime::now();
        let (subs, mut cons) =
            constant_eq_simplification(cons_equalities, &forbidden, &field, &mut substitution_log);
        LinkedList::append(&mut lconst, &mut cons);
        let substitutions = build_encoded_fast_substitutions(subs);
        for constraint in &mut linear {
            if fast_encoded_constraint_substitution(constraint, &substitutions, &field) {
                C::fix_constraint(constraint, &field);
            }
        }
        for signal in substitutions.keys().cloned() {
            deleted.insert(signal);
        }
        let _dur = now.elapsed().unwrap().as_millis();
        // println!("End of constant assignment simplification: {} ms", dur);
        substitutions
    };

    let relevant_signals = {
        // println!("Start building relevant");
        let now = SystemTime::now();
        let mut relevant = HashSet::new();
        let iter = EncodingIterator::new(&smp.dag_encoding);
        build_relevant_set(iter, &mut relevant, &single_substitutions, &cons_substitutions);
        let _dur = now.elapsed().unwrap().as_millis();
        // println!("Relevant built: {} ms", dur);
        relevant
    };

    let linear_substitutions = if apply_linear {
        let now = SystemTime::now();
        let (subs, mut cons) = linear_simplification(
            &mut substitution_log,
            linear,
            Arc::clone(&forbidden),
            no_labels,
            &field,
            use_old_heuristics,
        );
        // println!("Building substitution map");
        let now0 = SystemTime::now();
        let mut only_relevant = LinkedList::new();
        for substitution in subs {
            deleted.insert(*substitution.from());
            if relevant_signals.contains(substitution.from()) {
                only_relevant.push_back(substitution);
            }
        }
        let substitutions = build_encoded_fast_substitutions(only_relevant);
        let _dur0 = now0.elapsed().unwrap().as_millis();
        // println!("End of substitution map: {} ms", dur0);
        let _dur = now.elapsed().unwrap().as_millis();
        // println!("End of cluster simplification: {} ms", dur);
        LinkedList::append(&mut lconst, &mut cons);
        for constraint in &mut lconst {
            if fast_encoded_constraint_substitution(constraint, &substitutions, &field) {
                C::fix_constraint(constraint, &field);
            }
        }
        substitutions
    } else {
        LinkedList::append(&mut lconst, &mut linear);
        HashMap::with_capacity(0)
    };

    let (with_linear, mut constraint_storage) = {
        // println!("Building constraint storage");
        let now = SystemTime::now();
        let mut frames = LinkedList::new();
        LinkedList::push_back(&mut frames, single_substitutions);
        LinkedList::push_back(&mut frames, cons_substitutions);
        LinkedList::push_back(&mut frames, linear_substitutions);
        let iter = EncodingIterator::new(&smp.dag_encoding);
        let mut storage = ConstraintStorage::new();
        let with_linear = obtain_and_simplify_non_linear(iter, &mut storage, &frames, &field);
        crate::state_utils::empty_encoding_constraints(&mut smp.dag_encoding);
        let _dur = now.elapsed().unwrap().as_millis();
        // println!("Storages built in {} ms", dur);
        if no_rounds > 0 {
            no_rounds -= 1;
        }
        (with_linear, storage)
    };

    let mut round_id = 0;
    let _ = round_id;
    let mut linear = with_linear;
    let mut apply_round = apply_linear && no_rounds > 0 && !linear.is_empty();
    let mut non_linear_map = if apply_round || remove_unused {
        // println!("Building non-linear map");
        let now = SystemTime::now();
        let non_linear_map = build_non_linear_signal_map(&constraint_storage);
        let _dur = now.elapsed().unwrap().as_millis();
        // println!("Non-linear was built in {} ms", dur);
        non_linear_map
    } else {
        SignalToConstraints::with_capacity(0)
    };
    while apply_round {
        let now = SystemTime::now();
        // println!("Number of linear constraints: {}", linear.len());
        let (substitutions, mut constants) = linear_simplification(
            &mut substitution_log,
            linear,
            Arc::clone(&forbidden),
            no_labels,
            &field,
            use_old_heuristics,
        );

        for sub in &substitutions {
            deleted.insert(*sub.from());
        }
        lconst.append(&mut constants);
        for constraint in &mut lconst {
            for substitution in &substitutions {
                C::apply_substitution(constraint, substitution, &field);
            }
            C::fix_constraint(constraint, &field);
        }
        linear = apply_substitution_to_map(
            &mut constraint_storage,
            &mut non_linear_map,
            &substitutions,
            &field,
        );
        round_id += 1;
        no_rounds -= 1;
        apply_round = !linear.is_empty() && no_rounds > 0;
        let _dur = now.elapsed().unwrap().as_millis();
        // println!("Iteration no {} took {} ms", round_id, dur);
    }

    for constraint in linear {
        if remove_unused {
            let signals = C::take_cloned_signals(&constraint);
            let c_id = constraint_storage.add_constraint(constraint);
            for signal in signals {
                if let Some(list) = non_linear_map.get_mut(&signal) {
                    list.push_back(c_id);
                } else {
                    let mut new = LinkedList::new();
                    new.push_back(c_id);
                    non_linear_map.insert(signal, new);
                }
            }
        } else {
            constraint_storage.add_constraint(constraint);
        }
    }
    for mut constraint in lconst {
        if remove_unused {
            C::fix_constraint(&mut constraint, &field);
            let signals = C::take_cloned_signals(&constraint);
            let c_id = constraint_storage.add_constraint(constraint);
            for signal in signals {
                if let Some(list) = non_linear_map.get_mut(&signal) {
                    list.push_back(c_id);
                } else {
                    let mut new = LinkedList::new();
                    new.push_back(c_id);
                    non_linear_map.insert(signal, new);
                }
            }
        } else {
            C::fix_constraint(&mut constraint, &field);
            constraint_storage.add_constraint(constraint);
        }
    }

    let erased =
        crate::non_linear_simplification::simplify(&mut constraint_storage, &forbidden, &field);

    for signal in erased {
        deleted.insert(signal);
    }

    let _trash = constraint_storage.extract_with(&|c| C::is_empty(c));

    if smp.plonk_simplification {
        // At this point call to normalize all constraints
        // // if we are in PLONK mode

        let mut auxiliary_signals: BTreeMap<(usize, usize, BigInt, BigInt), usize> =
            BTreeMap::new();
        let mut cadical_output: Option<fs::File> = None;

        // Benchmark mode dispatch and CSV export are intentionally disabled.
        // Greedy optimization retained for comparison:
        if smp.apply_eager_plonk {
            let mut expressions_to_fix: Vec<(usize, BTreeMap<usize, BigInt>, usize)> = Vec::new();

            println!("Number of original constraints: {}", constraint_storage.get_ids().len());
            for i in constraint_storage.get_ids() {
                let constraint = constraint_storage.read_constraint(i).unwrap();

                if !constraint.is_plonk() {
                    let (expressions, _) = constraint.vars_to_solve_plonk_with_total();

                    for (expr, num_vars) in expressions {
                        let expr_btree: BTreeMap<usize, BigInt> =
                            expr.iter().map(|(signal, coeff)| (*signal, coeff.clone())).collect();

                        expressions_to_fix.push((i, expr_btree, num_vars));
                    }
                }
            }

            let start = Instant::now();
            println!("build_expr_clusters starts");

            let clusters = build_expr_clusters(&expressions_to_fix, &field);

            println!("build_expr_clusters took: {:?}", start.elapsed());

            for initial_cluster in &clusters {
                let initial_constraint_ids: BTreeSet<usize> = initial_cluster
                    .iter()
                    .map(|&expression_id| expressions_to_fix[expression_id].0)
                    .collect();

                let mut expressions: Vec<(usize, BTreeMap<usize, BigInt>, usize)> = Vec::new();

                let mut expression_ids_by_constraint: BTreeMap<usize, Vec<usize>> = BTreeMap::new();

                for &constraint_id in &initial_constraint_ids {
                    let constraint = constraint_storage.read_constraint(constraint_id).unwrap();

                    if !constraint.is_plonk() {
                        let (new_expressions, _) = constraint.vars_to_solve_plonk_with_total();

                        for (expression, num_vars) in new_expressions {
                            let expression_btree: BTreeMap<usize, BigInt> = expression
                                .iter()
                                .map(|(signal, coefficient)| (*signal, coefficient.clone()))
                                .collect();

                            let expression_id = expressions.len();

                            expressions.push((constraint_id, expression_btree, num_vars));

                            expression_ids_by_constraint
                                .entry(constraint_id)
                                .or_insert_with(Vec::new)
                                .push(expression_id);
                        }
                    }
                }

                if expressions.is_empty() {
                    continue;
                }

                println!(
                    "Processing initial cluster with {} pending expressions",
                    expressions.len()
                );

                let mut active_expressions = expressions.len(); //BTreeSet<usize> = (0..expressions.len()).collect();
                let initial_expression_ids: Vec<usize> = (0..expressions.len()).collect(); // active_expression_ids.iter().copied().collect();
                                                                                           // let (mut pairs_by_expression, mut frequencies, mut pairs_by_frequency) = count_variable_pairs(&initial_expression_ids, &expressions, &field);
                let (mut pairs_by_expression, mut occurences, mut pairs_by_frequency) =
                    count_variable_pairs(&initial_expression_ids, &expressions, &field);
                let mut finalizing_single_occurrence_pairs = false;

                while active_expressions > 0 {
                    let selected = if finalizing_single_occurrence_pairs {
                        select_any_occurrence_pair(&occurences).map(|(pair, _)| (pair, 1))
                    } else {
                        select_most_frequent_pair(&pairs_by_frequency)
                    };

                    let (pair, frequency) = match selected {
                        Some(candidate) => candidate,
                        None => {
                            if !finalizing_single_occurrence_pairs {
                                //println!("Finalizing single-occurrence pairs for this cluster")
                                finalizing_single_occurrence_pairs = true;
                                continue;
                            }
                            println!("No applicable pair found");
                            break;
                        }
                    };

                    // println!("Selected pair {:?} with frequency {}", pair, frequency);

                    // let active_cluster: Vec<usize> = active_expression_ids.iter().copied().collect();
                    // Only the expressions that contain the pair, not the whole active cluster
                    let occurrence_ids: Vec<usize> = occurences
                        .get(&pair)
                        .map(|expression_ids| expression_ids.iter().copied().collect())
                        .unwrap_or_default();

                    let (_auxiliary, modified_constraint_ids) = apply_pair_to_cluster(
                        &mut constraint_storage,
                        //&active_cluster,
                        &occurrence_ids,
                        &expressions,
                        pair,
                        &mut auxiliary_signals,
                        &mut max_signal,
                        &mut non_linear_map,
                        &field,
                    );

                    if modified_constraint_ids.is_empty() {
                        println!("No constraints were modified. Stopping cluster.");
                        break;
                    }

                    for constraint_id in modified_constraint_ids {
                        // Eliminates old appearances of the replaced pair
                        if let Some(old_expression_ids) =
                            expression_ids_by_constraint.remove(&constraint_id)
                        {
                            for expression_id in old_expression_ids {
                                // active_expression_ids.remove(&expression_id);
                                active_expressions -= 1;

                                for old_pair in &pairs_by_expression[expression_id] {
                                    // remove_pair_frequency(old_pair, &mut frequencies, &mut pairs_by_frequency);
                                    remove_pair_frequency(
                                        old_pair,
                                        expression_id,
                                        &mut occurences,
                                        &mut pairs_by_frequency,
                                    );
                                }
                            }
                        }

                        let constraint = constraint_storage.read_constraint(constraint_id).unwrap();

                        // If the constraint is not PLONK, adds its new pairs 3
                        if !constraint.is_plonk() {
                            let (new_expressions, _) = constraint.vars_to_solve_plonk_with_total();

                            for (expression, num_vars) in new_expressions {
                                let expression_btree: BTreeMap<usize, BigInt> = expression
                                    .iter()
                                    .map(|(signal, coefficient)| (*signal, coefficient.clone()))
                                    .collect();

                                let expression_id = expressions.len();

                                expressions.push((constraint_id, expression_btree, num_vars));

                                // Calculates only the pairs for this expression
                                let new_pairs =
                                    get_expression_pairs(&expressions[expression_id].1, &field);

                                for new_pair in &new_pairs {
                                    // add_pair_frequency(new_pair.clone(), &mut frequencies, &mut pairs_by_frequency);
                                    add_pair_frequency(
                                        new_pair.clone(),
                                        expression_id,
                                        &mut occurences,
                                        &mut pairs_by_frequency,
                                    );
                                }

                                pairs_by_expression.push(new_pairs);
                                // active_expression_ids.insert(expression_id);
                                active_expressions += 1;

                                expression_ids_by_constraint
                                    .entry(constraint_id)
                                    .or_insert_with(Vec::new)
                                    .push(expression_id);
                            }
                        }
                    }
                }
            }
        } else if smp.apply_sat_plonk {
            let mut expressions_to_fix: Vec<(usize, BTreeMap<usize, BigInt>, usize)> = Vec::new();
            for i in constraint_storage.get_ids() {
                let constraint = constraint_storage.read_constraint(i).unwrap();
                if !constraint.is_plonk() {
                    let (expressions, _) = constraint.vars_to_solve_plonk_with_total();
                    for (expr, num_vars) in expressions {
                        let expr_btree: BTreeMap<usize, BigInt> =
                            expr.iter().map(|(signal, coeff)| (*signal, coeff.clone())).collect();

                        expressions_to_fix.push((i, expr_btree, num_vars));
                    }
                }
            }

            // let original_constraint_ids: BTreeSet<usize> =
            //     expressions_to_fix.iter().map(|(constraint_id, _, _)| *constraint_id).collect();
            // let original_constraints: BTreeMap<usize, C> = original_constraint_ids
            //     .into_iter()
            //     .map(|constraint_id| {
            //         let constraint = constraint_storage
            //             .read_constraint(constraint_id)
            //             .expect("SAT input constraint must exist");
            //         (constraint_id, constraint)
            //     })
            //     .collect();

            let start = Instant::now();
            println!("build_expr_clusters starts");
            let clusters = build_expr_clusters(&expressions_to_fix, &field);
            println!("build_expr_clusters took: {:?}", start.elapsed());

            cadical_output = Some(
                fs::File::create("output_32")
                    .expect("Could not create CaDiCaL SAT log file 'output'"),
            );
            let mut auxiliary_constraint_ids: BTreeMap<usize, usize> = BTreeMap::new();
            let expressions_to_fix = Arc::new(expressions_to_fix);
            let clusters = Arc::new(clusters);
            solve_cadical_parallel(&expressions_to_fix, &clusters, &field, |i, solved| {
                let cadical_out =
                    cadical_output.as_mut().expect("CaDiCaL SAT log file was not opened");

                cadical_out
                    .write_all(solved.log.as_bytes())
                    .expect("Failed to write to CaDiCaL SAT log file");

                apply_cluster_solution(
                    &mut constraint_storage,
                    &expressions_to_fix,
                    &clusters[i],
                    &mut auxiliary_signals,
                    &mut max_signal,
                    &mut non_linear_map,
                    &field,
                    i,
                    &mut auxiliary_constraint_ids,
                    solved.solution,
                );
            });

            restore_plonk_constraints(
                &mut constraint_storage,
                &auxiliary_signals,
                &auxiliary_constraint_ids,
                &mut non_linear_map,
                &mut deleted,
                &field,
            );
        }

        // println!("\n========================================");
        // println!("       FINAL CONSTRAINTS");
        // println!("========================================");
        // println!("Estimated auxiliary-variable upper bound: {}", estimated_auxiliary_variables);
        // println!("Auxiliary variables introduced by Z3: {}", auxiliary_signals.len());

        let mut final_plonk = 0;
        let mut final_non_plonk = 0;

        for constraint_id in constraint_storage.get_ids() {
            let constraint = constraint_storage.read_constraint(constraint_id).unwrap();

            // println!("\nConstraint {}:", constraint_id);
            // fn print_expression(expr: &HashMap<usize, BigInt>) {
            //     print!("{{");

            //     for (signal, coefficient) in expr {
            //         print!("{} * x{}, ", coefficient, signal);
            //     }

            //     println!("}}");
            // }

            // print!("  A = ");
            // print_expression(&constraint.a());

            // print!("  B = ");
            // print_expression(&constraint.b());

            // print!("  C = ");
            // print_expression(&constraint.c());

            let constant = C::constant_coefficient();
            let count_variables = |expression: &HashMap<usize, BigInt>| {
                expression
                    .iter()
                    .filter(|(signal, coefficient)| {
                        **signal != constant && **coefficient != BigInt::from(0)
                    })
                    .count()
            };
            let mut distinct_variables = HashSet::new();
            for expression in [&constraint.a(), &constraint.b(), &constraint.c()] {
                distinct_variables.extend(
                    expression
                        .iter()
                        .filter(|(signal, coefficient)| {
                            **signal != constant && **coefficient != BigInt::from(0)
                        })
                        .map(|(signal, _)| *signal),
                );
            }

            // println!(
            //     "  Remaining variables after reconstruction: A={}, B={}, C={}, distinct in constraint={}",
            //     count_variables(constraint.a()),
            //     count_variables(constraint.b()),
            //     count_variables(constraint.c()),
            //     distinct_variables.len()
            // );

            if constraint.is_plonk() {
                final_plonk += 1;
            } else {
                final_non_plonk += 1;
            }
        }

        if let Some(output) = cadical_output.as_mut() {
            writeln!(output, "\n========================================")
                .expect("Failed to write constraint summary to output");
            writeln!(output, "Constraints PLONK: {}", final_plonk)
                .expect("Failed to write constraint summary to output");
            writeln!(output, "Constraints NO PLONK: {}", final_non_plonk)
                .expect("Failed to write constraint summary to output");
            writeln!(output, "Total: {}", final_plonk + final_non_plonk)
                .expect("Failed to write constraint summary to output");
            writeln!(output, "========================================\n")
                .expect("Failed to write constraint summary to output");

            output.flush().expect("Failed to flush CaDiCaL SAT log file");
        } else {
            println!("\n========================================");
            println!("Constraints PLONK: {}", final_plonk);
            println!("Constraints NO PLONK: {}", final_non_plonk);
            println!("Total: {}", final_plonk + final_non_plonk);
            println!("========================================\n");
        }
    }

    let signal_map = {
        // println!("Rebuild witness");
        let now = SystemTime::now();
        let signal_map =
            rebuild_witness(max_signal, &mut deleted, &forbidden, non_linear_map, remove_unused);
        let _dur = now.elapsed().unwrap().as_millis();
        // println!("End of rebuild witness: {} ms", dur);
        signal_map
    };

    // count the number of deleted inputs
    let max_value_input = smp.no_public_outputs + smp.no_public_inputs + smp.no_private_inputs;
    let mut deleted_inputs = 0;
    for signal in &deleted {
        if signal >= &(smp.no_public_outputs + 1) && signal <= &max_value_input {
            deleted_inputs += 1;
        }
    }

    if let Some(w) = substitution_log {
        w.end().unwrap();
    }
    // println!("NO CONSTANTS: {}", constraint_storage.no_constants());
    (constraint_storage, signal_map, smp.no_private_inputs - deleted_inputs)
}

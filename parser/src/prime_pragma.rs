// Checks of the 'pragma prime' directives of the files of a project against the prime used in
// the compilation. Each check produces at most one report for the whole project, which groups
// all the files where the problem appears.

use program_structure::ast::{Meta, PrimePragma};
use program_structure::constants::PRIME_NAMES;
use program_structure::error_code::ReportCode;
use program_structure::error_definition::{Report, ReportCollection};
use program_structure::file_definition::FileID;

const GENERIC: &str = "generic";
const BN128: &str = "bn128";

// The 'pragma prime' directives of a file of the project
pub struct FilePrimePragmas {
    pub path: String,
    pub file_id: FileID,
    pub pragmas: Vec<PrimePragma>,
}

// Warning produced when the circuit is compiled for bn128
pub fn check_prime_security(prime: &str) -> Option<Report> {
    if prime != BN128 {
        return None;
    }
    let mut report = Report::warning(
        "The security of prime bn128 is compromised: after the improvements of the number field sieve attacks (exTNFS), its security level is estimated at around 100 bits, instead of the 128 bits it was designed for".to_string(),
        ReportCode::Bn128SecurityWarning,
    );
    report.add_note("If your proving system supports it, consider compiling the circuit for a prime with a higher security level, like bls12381 (the default prime)".to_string());
    Some(report)
}

// Returns the warnings and the errors produced by the 'pragma prime' directives of the files:
// - Files without 'pragma prime': warning. If the prime used is not bn128, it also says that
//   they may come from an old version of circomlib, written only for bn128.
// - Names that are neither 'generic' nor a supported prime: error.
// - Files with more than one 'pragma prime': error, suggesting for each file a single directive
//   with all its primes.
// - Redundant names in a 'pragma prime' ('generic' together with other primes, or a repeated
//   prime): warning, suggesting for each file the directive without them.
// - Files whose 'pragma prime' declares neither 'generic' nor the prime used: error. Only checked
//   in files without other pragma prime errors, since their list of primes is not reliable
//   until those are fixed.
pub fn check_prime_pragmas(files: &[FilePrimePragmas], prime: &str) -> (ReportCollection, ReportCollection) {
    let mut without_pragma: Vec<&FilePrimePragmas> = Vec::new();
    let mut unknown_names: Vec<(&FilePrimePragmas, &Meta, &str)> = Vec::new();
    let mut multiple_pragmas: Vec<&FilePrimePragmas> = Vec::new();
    let mut redundant_names: Vec<(&FilePrimePragmas, Vec<&Meta>)> = Vec::new();
    let mut not_declared: Vec<(&FilePrimePragmas, Vec<&str>)> = Vec::new();
    for file in files {
        if file.pragmas.is_empty() {
            without_pragma.push(file);
            continue;
        }
        let unknown_before = unknown_names.len();
        for (_, names) in &file.pragmas {
            for (meta, name) in names {
                if !is_valid_name(name) {
                    unknown_names.push((file, meta, name));
                }
            }
        }
        let has_unknown_names = unknown_names.len() > unknown_before;
        if file.pragmas.len() > 1 {
            // the single directive suggested for the file already leaves out the redundant names
            multiple_pragmas.push(file);
            continue;
        }
        let names = &file.pragmas[0].1;
        let redundant = find_redundant_names(names);
        if !redundant.is_empty() {
            redundant_names.push((file, redundant));
        }
        let primes = simplify_primes(names.iter().map(|(_, name)| name.as_str()));
        if !has_unknown_names && !primes.contains(&GENERIC) && !primes.contains(&prime) {
            not_declared.push((file, primes));
        }
    }

    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    if !without_pragma.is_empty() {
        warnings.push(produce_no_prime_pragma_report(&without_pragma, prime));
    }
    if !redundant_names.is_empty() {
        warnings.push(produce_redundant_primes_report(&redundant_names));
    }
    if !unknown_names.is_empty() {
        errors.push(produce_unknown_primes_report(&unknown_names));
    }
    if !multiple_pragmas.is_empty() {
        errors.push(produce_multiple_prime_pragmas_report(&multiple_pragmas));
    }
    if !not_declared.is_empty() {
        errors.push(produce_prime_not_declared_report(&not_declared, prime));
    }
    (warnings, errors)
}

fn is_valid_name(name: &str) -> bool {
    name == GENERIC || PRIME_NAMES.contains(&name)
}

// The redundant names of a 'pragma prime': if it declares 'generic', every other name (a
// repeated 'generic' included); otherwise, every repetition of a prime. Unknown names are left
// out: they have their own error.
fn find_redundant_names(names: &[(Meta, String)]) -> Vec<&Meta> {
    let generic_index = names.iter().position(|(_, name)| name == GENERIC);
    names
        .iter()
        .enumerate()
        .filter(|(i, (_, name))| {
            is_valid_name(name)
                && match generic_index {
                    Some(index) => *i != index,
                    None => names[..*i].iter().any(|(_, previous)| previous == name),
                }
        })
        .map(|(_, (meta, _))| meta)
        .collect()
}

// The primes declared by a list of names, as they should be written: 'generic' alone if it is
// declared, otherwise every supported prime once, in order. Unknown names are left out: they
// have their own error.
fn simplify_primes<'a>(names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut primes = Vec::new();
    for name in names {
        if name == GENERIC {
            return vec![GENERIC];
        }
        if PRIME_NAMES.contains(&name) && !primes.contains(&name) {
            primes.push(name);
        }
    }
    primes
}

fn directive(primes: &[&str]) -> String {
    if primes.is_empty() {
        "pragma prime <prime1>, ..., <primeN>;".to_string()
    } else {
        format!("pragma prime {};", primes.join(", "))
    }
}

fn distinct<'a>(items: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut result = Vec::new();
    for item in items {
        if !result.contains(&item) {
            result.push(item);
        }
    }
    result
}

// "file <path>" for a single file, "<n> files" otherwise
fn files_text(paths: &[&str]) -> String {
    if paths.len() == 1 {
        format!("file {}", paths[0])
    } else {
        format!("{} files", paths.len())
    }
}

// "<intro>: <item>" for a single file, or "<intro>:" followed by a line "<path>: <item>" per file
fn per_file_note(intro: &str, items: &[(&str, String)]) -> String {
    if items.len() == 1 {
        format!("{}: {}", intro, items[0].1)
    } else {
        let mut note = format!("{}:", intro);
        for (path, item) in items {
            note.push_str(&format!("\n    {}: {}", path, item));
        }
        note
    }
}

fn produce_no_prime_pragma_report(files: &[&FilePrimePragmas], prime: &str) -> Report {
    let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
    let message = if prime == BN128 {
        format!("Missing pragma prime in {}", files_text(&paths))
    } else {
        format!(
            "Missing pragma prime in {}, which may come from an old version of circomlib, written only for bn128, and may not be correct for prime {}",
            files_text(&paths), prime
        )
    };
    let mut report = Report::warning(message, ReportCode::NoPrimePragmaWarning);
    if paths.len() > 1 {
        report.add_note(format!("Files without pragma prime:\n    {}", paths.join("\n    ")));
    }
    let check_libraries = if prime == BN128 { "" } else { "Check that you are using the latest version of the libraries. " };
    let target = if paths.len() == 1 { "the file" } else { "each file" };
    report.add_note(format!(
        "{}At the beginning of {}, you should add the directive \"pragma prime generic;\" if it is valid for every prime, or \"pragma prime <prime1>, ..., <primeN>;\" with the primes it is valid for",
        check_libraries, target
    ));
    report
}

fn produce_redundant_primes_report(files: &[(&FilePrimePragmas, Vec<&Meta>)]) -> Report {
    let paths: Vec<&str> = files.iter().map(|(file, _)| file.path.as_str()).collect();
    let mut report = Report::warning(
        format!("Redundant primes in the pragma prime of {}", files_text(&paths)),
        ReportCode::RedundantPrimesInPragmaWarning,
    );
    let mut suggestions = Vec::new();
    for (file, redundant) in files {
        let names = &file.pragmas[0].1;
        let generic = names.iter().find(|(_, name)| name == GENERIC);
        if let Some((meta, _)) = generic {
            report.add_secondary(meta.location.clone(), file.file_id, Some("valid for every prime".to_string()));
        }
        let label = if generic.is_some() { "redundant" } else { "repeated" };
        for meta in redundant {
            report.add_primary(meta.location.clone(), file.file_id, label.to_string());
        }
        let primes = simplify_primes(names.iter().map(|(_, name)| name.as_str()));
        suggestions.push((file.path.as_str(), directive(&primes)));
    }
    report.add_note(per_file_note("Use instead", &suggestions));
    report
}

fn produce_unknown_primes_report(unknown_names: &[(&FilePrimePragmas, &Meta, &str)]) -> Report {
    let names = distinct(unknown_names.iter().map(|(_, _, name)| *name));
    let paths = distinct(unknown_names.iter().map(|(file, _, _)| file.path.as_str()));
    let mut report = Report::error(
        format!(
            "Unknown {} {} in the pragma prime of {}",
            if names.len() == 1 { "prime" } else { "primes" },
            names.join(", "),
            files_text(&paths)
        ),
        ReportCode::UnknownPrimeInPragmaError,
    );
    for (file, meta, _) in unknown_names {
        report.add_primary(meta.location.clone(), file.file_id, "unknown prime".to_string());
    }
    report.add_note(format!("The allowed names are {}, {}", GENERIC, PRIME_NAMES.join(", ")));
    report
}

fn produce_multiple_prime_pragmas_report(files: &[&FilePrimePragmas]) -> Report {
    let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
    let mut report = Report::error(
        format!("Multiple pragma prime directives in {}", files_text(&paths)),
        ReportCode::MultiplePragma,
    );
    let mut suggestions = Vec::new();
    for file in files {
        for (i, (meta, _)) in file.pragmas.iter().enumerate() {
            if i == 0 {
                report.add_secondary(meta.location.clone(), file.file_id, Some("first pragma prime".to_string()));
            } else {
                report.add_primary(meta.location.clone(), file.file_id, "another pragma prime".to_string());
            }
        }
        let all_names = file.pragmas.iter().flat_map(|(_, names)| names.iter().map(|(_, name)| name.as_str()));
        suggestions.push((file.path.as_str(), directive(&simplify_primes(all_names))));
    }
    report.add_note(per_file_note("Replace them by a single directive", &suggestions));
    report
}

fn produce_prime_not_declared_report(files: &[(&FilePrimePragmas, Vec<&str>)], prime: &str) -> Report {
    let paths: Vec<&str> = files.iter().map(|(file, _)| file.path.as_str()).collect();
    let mut report = Report::error(
        format!("Prime {}, used in the compilation, is not declared in the pragma prime of {}", prime, files_text(&paths)),
        ReportCode::PrimePragmaError,
    );
    for (file, primes) in files {
        let meta = &file.pragmas[0].0;
        report.add_primary(meta.location.clone(), file.file_id, format!("only valid for {}", primes.join(", ")));
    }
    report.add_note(format!(
        "Use the option --prime to select a prime declared in the pragma prime of the files, or use versions of the files that are valid for prime {}",
        prime
    ));
    report
}

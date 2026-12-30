use std::convert::TryInto;
use std::fs;
use std::process::Command;

fn compile_and_check_witness(
    test_name: &str,
    source: &str,
    input_json: &str,
    expected_outputs: &[u64],
) -> String {
    let dir = std::env::temp_dir().join(format!(
        "circom_test_{}_{}",
        test_name,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp test dir");

    let src_path = dir.join("circuit.circom");
    fs::write(&src_path, source).expect("write test circuit");

    let output = Command::new(env!("CARGO_BIN_EXE_circom"))
        .arg(&src_path)
        .arg("--wasm")
        .arg("--c")
        .arg("--O0")
        .arg("-o")
        .arg(&dir)
        .output()
        .expect("run circom");

    assert!(
        output.status.success(),
        "circom failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let cpp = fs::read_to_string(dir.join("circuit_cpp").join("circuit.cpp"))
        .expect("read generated C++ witness calculator");

    // If node is available, also execute the wasm witness generator end-to-end.
    if Command::new("node").arg("--version").output().is_ok() {
        let input_path = dir.join("input.json");
        let wtns_path = dir.join("witness.wtns");
        fs::write(&input_path, input_json).expect("write input.json");

        let run = Command::new("node")
            .arg(dir.join("circuit_js").join("generate_witness.js"))
            .arg(dir.join("circuit_js").join("circuit.wasm"))
            .arg(&input_path)
            .arg(&wtns_path)
            .output()
            .expect("run generate_witness.js");
        assert!(
            run.status.success(),
            "witness generation failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );

        let wtns = fs::read(&wtns_path).expect("read witness.wtns");
        let values = read_witness_outputs(&wtns, expected_outputs.len());
        assert_eq!(values, expected_outputs);
    }

    let _ = fs::remove_dir_all(&dir);
    cpp
}

fn read_witness_outputs(wtns: &[u8], count: usize) -> Vec<u64> {
    let n_sections = u32::from_le_bytes(wtns[8..12].try_into().unwrap());
    let mut off = 12usize;
    let mut n8 = 0usize;
    for _ in 0..n_sections {
        let id = u32::from_le_bytes(wtns[off..off + 4].try_into().unwrap());
        let len = u64::from_le_bytes(wtns[off + 4..off + 12].try_into().unwrap()) as usize;
        off += 12;
        if id == 1 {
            n8 = u32::from_le_bytes(wtns[off..off + 4].try_into().unwrap()) as usize;
        } else if id == 2 {
            return (1..=count)
                .map(|i| {
                    let start = off + i * n8;
                    u64::from_le_bytes(wtns[start..start + 8].try_into().unwrap())
                })
                .collect();
        }
        off += len;
    }
    panic!("witness section not found");
}

#[test]
fn while_condition_call_recomputes_each_iteration() {
    let source = r#"
pragma circom 2.0.0;

function id(x) { return x; }
function step_val(x) { return x * 2 + 1; }

function f(n) {
    var i = 0;
    var s = 0;
    while (id(i) < n) {
        s += step_val(i);
        i++;
        if (i > 5) {
            return 1000 + s;
        }
    }
    return s;
}

template Main() {
    signal input n;
    signal output o;
    signal output k;
    o <-- f(n);
    k <-- f(3);
}

component main = Main();
"#;
    // For n = 3: i = 0 (1), i = 1 (3), i = 2 (5) -> sum = 9.
    let cpp = compile_and_check_witness("while_call_cond", source, r#"{"n":"3"}"#, &[9, 9]);
    let while_pos = cpp.find("while(").expect("generated while loop");
    let before = &cpp[..while_pos];
    let after = &cpp[while_pos..];
    assert!(before.contains("id_"), "expected condition call before while loop");
    assert!(after.contains("id_"), "expected condition call to recompute inside while loop");
}

#[test]
fn for_condition_call_recomputes_each_iteration() {
    let source = r#"
pragma circom 2.0.0;

function id(x) { return x; }

function f(n) {
    var s = 0;
    for (var i = 0; id(i) < n; i++) {
        s += 10;
        if (i > 4) {
            return 1000 + s;
        }
    }
    return s;
}

template Main() {
    signal input n;
    signal output o;
    signal output k;
    o <-- f(n);
    k <-- f(3);
}

component main = Main();
"#;
    let cpp = compile_and_check_witness("for_call_cond", source, r#"{"n":"3"}"#, &[30, 30]);
    let while_pos = cpp.find("while(").expect("generated while loop");
    assert!(cpp[while_pos..].contains("id_"), "expected condition call to recompute inside for loop");
}

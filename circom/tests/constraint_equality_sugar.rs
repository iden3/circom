use std::fs;
use std::process::Command;

fn compile_wasm_and_c(test_name: &str, source: &str) {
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
        .arg("--r1cs")
        .arg("--wasm")
        .arg("--c")
        .arg("-o")
        .arg(&dir)
        .output()
        .expect("run circom");

    let _ = fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "circom failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn constraint_equality_with_ternary_operand_compiles() {
    let source = r#"
pragma circom 2.1.0;

template Main() {
    signal input a;
    signal input b;
    signal input x[2];
    for (var i = 0; i < 2; i++) {
        x[i] === (i ? 2 : 3);
    }
    a === (1 ? b : a);
    (1 ? b : a) === a;
}

component main = Main();
"#;
    compile_wasm_and_c("ce_ternary", source);
}

#[test]
fn constraint_equality_with_call_and_array_operands_compiles() {
    let source = r#"
pragma circom 2.1.0;

function inc(v) {
    return v + 1;
}

template Main() {
    signal input a;
    signal input b;
    a === inc(b);
    inc(b) === a;
    [a, b] === [inc(b), b];
}

component main = Main();
"#;
    compile_wasm_and_c("ce_call", source);
}

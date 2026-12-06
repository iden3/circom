use std::fs;
use std::process::Command;

fn compile_to_cpp(test_name: &str, source: &str) -> String {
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
    let _ = fs::remove_dir_all(&dir);
    cpp
}

#[test]
fn loop_call_with_unknown_assert_is_not_folded_to_constant() {
    let source = r#"
pragma circom 2.0.0;

function g(x) {
    assert(x < 100);
    return x;
}

template Main() {
    signal input a;
    signal output h[2];
    var v = a;
    for (var i = 0; i < 2; i++) {
        h[i] <-- g(v);
        v = 5;
    }
}

component main = Main();
"#;
    let cpp = compile_to_cpp("loop_assert_call", source);
    assert!(
        cpp.contains("g_0("),
        "expected g_0 call to remain in generated witness code instead of folding to a constant"
    );
}

#[test]
fn loop_call_with_conditional_log_is_not_folded_to_constant() {
    let source = r#"
pragma circom 2.0.0;

function g(x) {
    if (x == 1) {
        log("called");
    }
    return 7;
}

template Main() {
    signal input a;
    signal output h[2];
    for (var i = 0; i < 2; i++) {
        h[i] <-- g(i);
    }
}

component main = Main();
"#;
    let cpp = compile_to_cpp("loop_log_call", source);
    assert!(
        cpp.contains("g_0("),
        "expected g_0 call to remain in generated witness code so log runs at witness time"
    );
}

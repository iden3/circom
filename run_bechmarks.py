import os
import subprocess
import glob
from pathlib import Path

CIRCOM_BIN = "./target/release/circom"  # Ruta a tu binario compilado con --release
CIRCOMLIB_DIR = "../circomlib"
TEST_CIRCUITS = sorted(glob.glob(f"{CIRCOMLIB_DIR}/test/circuits/*.circom"))
CSV_OUT = "resultados_plonk_goldilocks.csv"
TMP_OUT = "/tmp/circom_bench_out"

MODES = ["naive_reuse", "greedy", "sat"]

os.makedirs(TMP_OUT, exist_ok=True)
if os.path.exists(CSV_OUT):
    os.remove(CSV_OUT)

for circuit_path in TEST_CIRCUITS:
    circuit_name = Path(circuit_path).stem
    for mode in MODES:
        print(f"[{circuit_name}] Ejecutando modo: {mode}...")
        env = os.environ.copy()
        env["CIRCOM_PLONK_MODE"] = mode
        env["CIRCOM_BENCH_CSV"] = os.path.abspath(CSV_OUT)
        env["CIRCOM_BENCH_CIRCUIT"] = circuit_name

        cmd = [
            CIRCOM_BIN,
            circuit_path,
            "--r1cs",
            "--O1_plonk",
            "--prime", "goldilocks",
            "--apply_sat_plonk",
            "-o", TMP_OUT,
        ]

        try:
            subprocess.run(cmd, env=env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=360)
        except subprocess.TimeoutExpired:
            print(f"  -> TIMEOUT en {circuit_name} ({mode})")
        except subprocess.CalledProcessError as e:
            print(f"  -> ERROR en {circuit_name} ({mode}): {e.stderr.decode().strip()}")

print(f"\nBenchmark finalizado. Resultados guardados en {CSV_OUT}")
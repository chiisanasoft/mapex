use which::which;

/// このクレートのビルドは `bpf-linker` に依存する（Cargo の依存関係としては宣言できない）。
/// `bpf-linker` の実体が変わったら再ビルドされるようにする。aya-template と同じ方法。
fn main() {
    let bpf_linker = which("bpf-linker").unwrap();
    println!("cargo:rerun-if-changed={}", bpf_linker.to_str().unwrap());
}

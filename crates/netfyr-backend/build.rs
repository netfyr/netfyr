use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    if env::var_os("CARGO_FEATURE_MTU_TOPOLOGY_BPF").is_none() {
        return;
    }
    let source = "bpf/mtu_topology.bpf.c";
    println!("cargo:rerun-if-changed={source}");
    println!("cargo:rerun-if-changed=bpf");
    println!("cargo:rerun-if-env-changed=NETFYR_BPF_CLANG");
    let clang = env::var_os("NETFYR_BPF_CLANG").unwrap_or_else(|| "clang".into());
    let target = match env::var("CARGO_CFG_TARGET_ENDIAN").as_deref() {
        Ok("little") => "bpfel",
        Ok("big") => "bpfeb",
        _ => panic!("Unknown target endianness for the MTU topology probe"),
    };
    let object = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo's output directory"))
        .join("mtu_topology.bpf.o");
    let status = Command::new(clang)
        .args([
            "-target", target, "-O2", "-g", "-Wall", "-Werror", "-c", source, "-o",
        ])
        .arg(object)
        .status()
        .expect("The mtu-topology-bpf feature requires Clang with a BPF target");
    assert!(status.success(), "Could not compile the MTU topology probe");
}

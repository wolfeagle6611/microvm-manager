fn main() {
    let protos = [
        "proto/mm/v1/common.proto",
        "proto/mm/v1/errors.proto",
        "proto/mm/v1/exec.proto",
        "proto/mm/v1/control.proto",
        "proto/mm/v1/internal.proto",
        "proto/mm/v1/node.proto",
    ];
    for p in protos {
        println!("cargo:rerun-if-changed={p}");
    }

    tonic_prost_build::configure()
        .build_client(true)
        .build_server(true)
        .compile_protos(&protos, &["proto"])
        .expect("failed to compile proto files");
}

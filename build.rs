fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        let source = "src/rocks_source/secondary/monitor_memtable.cc";
        println!("cargo:rerun-if-changed={source}");
        let rocks = "vendor/librocksdb-sys/rocksdb";
        cc::Build::new()
            .cpp(true)
            .std("c++20")
            .define("NDEBUG", "1")
            .define("ROCKSDB_PLATFORM_POSIX", "1")
            .define("ROCKSDB_LIB_IO_POSIX", "1")
            .include(rocks)
            .include(format!("{rocks}/include"))
            .include(std::env::var_os("DEP_LZ4_INCLUDE").expect("lz4 headers"))
            .file(source)
            .compile("cta_monitor_memtable");
    }
    println!("cargo:rerun-if-changed=src/web/timeline.proto");
    prost_build::compile_protos(&["src/web/timeline.proto"], &["src/web"])
        .expect("compile the NAV browser Protobuf contract (requires protoc)");
    println!("cargo:rerun-if-changed=src/position_archive/storage.proto");
    prost_build::compile_protos(
        &["src/position_archive/storage.proto"],
        &["src/position_archive"],
    )
    .expect("compile the Manager position archive storage contract (requires protoc)");
    println!("cargo:rerun-if-changed=src/native_futures/position_target.proto");
    tonic_prost_build::configure()
        .compile_protos(
            &["src/native_futures/position_target.proto"],
            &["src/native_futures"],
        )
        .expect("compile the native Exec target contract (requires protoc)");
}

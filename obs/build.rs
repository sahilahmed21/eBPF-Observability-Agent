use aya_build::{Package, Toolchain};

fn main() -> anyhow::Result<()> {
    aya_build::build_ebpf(
        [Package {
            name: "obs-ebpf",
            root_dir: concat!(env!("CARGO_MANIFEST_DIR"), "/../obs-ebpf"),
            ..Default::default()
        }],
        Toolchain::default(),
    )
}

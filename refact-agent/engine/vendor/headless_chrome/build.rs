use auto_generate_cdp::init;
use std::path::PathBuf;

fn main() {
    println!("cargo::rerun-if-changed=json");
    println!("cargo::rerun-if-changed=build.rs");
    init();

    // auto_generate_cdp 0.4.6 drops object-valued properties such as Runtime auxData.
    let generated =
        PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("protocol.rs");
    let mut protocol = std::fs::read_to_string(&generated).expect("read generated CDP protocol");
    let start = protocol
        .find("struct ExecutionContextDescription")
        .expect("generated ExecutionContextDescription");
    let end = start + protocol[start..].find('}').expect("end of context struct");
    if !protocol[start..end].contains("pub aux_data") {
        protocol.insert_str(
            end,
            "\n            #[serde(default, rename = \"auxData\", skip_serializing_if = \"Option::is_none\")]\n            pub aux_data: Option<serde_json::Value>,\n        ",
        );
        std::fs::write(generated, protocol).expect("write generated CDP protocol with auxData");
    }
}

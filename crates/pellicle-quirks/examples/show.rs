//! Print the detected system and the quirks pellicle would apply.
//!   cargo run -p pellicle-quirks --example show [/dev/dri/renderD128]
fn main() {
    let mut system = pellicle_quirks::System::detect();
    if let Some(node) = std::env::args().nth(1) {
        system = system.with_render_node(node.as_ref());
    }
    let table = pellicle_quirks::Table::load();
    for w in &table.warnings {
        eprintln!("warning: {w}");
    }
    println!("{system:#?}");
    println!("{:#?}", table.resolve(&system));
}

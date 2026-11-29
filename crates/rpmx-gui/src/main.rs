//! `rpmx-gui` Phase 0 scaffold (Relm4 / GTK4 UI arrives in Phase 3).

use clap::Parser;
use rpmx_core::APP_ID;

#[derive(Debug, Parser)]
#[command(name = "rpmx-gui", version, about)]
struct GuiArgs {}

fn main() {
    let _ = GuiArgs::parse();
    println!("rpmx-gui ({APP_ID}) placeholder — Relm4 UI scheduled for Phase 3.");
}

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

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn gui_cli_definition_is_valid() {
        GuiArgs::command().debug_assert();
        assert_eq!(APP_ID, "io.github.aka_0x4C3DD.rpmx");
    }
}

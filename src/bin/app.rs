#![windows_subsystem = "windows"]

mod launcher;

fn main() -> anyhow::Result<()> {
    launcher::run()
}

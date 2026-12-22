//! hello-overlay-rs: proves the Rust -> overlay pipeline works.
fn main() {
    let exe = std::env::current_exe().unwrap_or_default();
    println!(
        "\x1b[36m░▒▓\x1b[0m hello from Rust overlay \x1b[2m({})\x1b[0m",
        exe.display()
    );
    if let Some(p) = overlay::real("ls") {
        println!("    real ls is {}", p.display());
    }
}

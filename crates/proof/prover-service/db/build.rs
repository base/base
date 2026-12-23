//! Re-run Cargo compilation when SQL migration files change.

fn main() {
    println!("cargo:rerun-if-changed=migrations");
}

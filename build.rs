//! Puts the icon into the program. The window uses the one with the number 1.

fn main() {
    println!("cargo:rerun-if-changed=assets/app/app.rc");
    println!("cargo:rerun-if-changed=assets/app/icon.ico");
    embed_resource::compile("assets/app/app.rc", embed_resource::NONE).manifest_required().expect("icon");
}

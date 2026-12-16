//! Embarque l'icone dans l'exe : Explorateur Windows et raccourci deploy-gui.exe.lnk.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        .compile()
        .expect("integration de assets/icon.ico impossible");
}

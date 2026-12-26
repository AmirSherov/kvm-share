fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon.ico")
        .set_manifest_file("assets/app.manifest")
        .set("ProductName", "KVM Share")
        .set("FileDescription", "KVM Share")
        .set("CompanyName", "Amir Sherov")
        .set("LegalCopyright", "MIT License")
        .set_language(0x0419);
    res.compile().expect("ресурсы Windows");
}

fn main() {
    #[cfg(windows)]
    {
        if std::path::Path::new("assets/phonecam.ico").exists() {
            let mut res = winresource::WindowsResource::new();
            if let Ok(rc) = std::env::var("RC_x86_64_pc_windows_gnu") {
                res.set_windres_path(&rc);
            }
            if let Ok(ar) = std::env::var("AR_x86_64_pc_windows_gnu") {
                res.set_ar_path(&ar);
            }
            res.set_icon("assets/phonecam.ico");
            res.set("ProductName", "PhoneCam");
            res.set("FileDescription", "PhoneCam — iPhone & Android Webcam for Windows");
            if let Err(e) = res.compile() {
                println!("cargo:warning=Could not embed Windows icon: {e}");
            }
        }
    }
}

fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "AI Song Remaster");
        res.set("FileDescription", "AI Song Remaster Studio");
        if let Err(e) = res.compile() {
            panic!("Failed to compile Windows icon resource: {e}");
        }
    }
}

//زومبر كومبر 12/11/2026

fn main() {
    #[cfg(windows)]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("clotch.ico");
        res.set("ProductName", "Clotch");
        res.set("FileDescription", "Clotch Gaming Highlights Recorder");
        if let Err(e) = res.compile() {
            eprintln!("Warning: failed to compile Windows resource: {e}");
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "iOStreamer");
        res.set("FileDescription", "iOStreamer — iOS 有線無損影音串流與鍵鼠回控");
        if let Err(e) = res.compile() {
            panic!("failed to compile Windows icon resource: {e}");
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=assets/tokenbuddy.ico");
    #[cfg(windows)]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/tokenbuddy.ico")
            .set("ProductName", "TokenBuddy")
            .set("FileDescription", "TokenBuddy - AI Agent Harness")
            .set("ProductVersion", "0.1.0.0")
            .set("FileVersion", "0.1.0.0")
            .set("OriginalFilename", "tokenbuddy.exe")
            .set("LegalCopyright", "TokenBuddy");
        res.compile().expect("编译 Windows 资源失败");
    }
}

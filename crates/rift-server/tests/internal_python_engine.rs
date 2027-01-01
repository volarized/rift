//! A libtest executable enters the Python service through this exact test.

#[tokio::test]
#[ignore = "child entry point for the internal Python engine"]
async fn serve() {
    use std::io::Write as _;
    if std::env::var_os("RIFT_INTERNAL_ENGINE_TEST").is_none() {
        return;
    }
    std::io::stdout().write_all(&[0]).expect("test header");
    std::io::stdout().flush().expect("test header flushed");
    super::serve_python_engine(|method| {
        if method == "initialize" && std::path::Path::new("slow-start").is_file() {
            std::fs::rename("slow-start", "prepared").expect("one slow initialization");
            std::thread::sleep(std::time::Duration::from_millis(2200));
        }
        if method == "textDocument/diagnostic" && std::path::Path::new("stall-once").is_file() {
            std::fs::rename("stall-once", "entered").expect("one blocked answer");
            std::fs::write("child-pid", std::process::id().to_string()).expect("pid");
            loop {
                std::thread::park();
            }
        }
    })
    .await;
}

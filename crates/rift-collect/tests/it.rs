//! Every integration test of this crate, as one executable: one link, and each shared
//! helper module compiled once. A test file is a module here; a file missing from this list
//! is not compiled.

mod cli;
mod collection;
mod jvm;
mod jvm_bindings;

#[cfg(feature = "runtime")]
mod compiler {
    use std::ffi::OsStr;
    use std::io::{self, Write as _};

    use rift_lsp::Framing;
    use tokio::process::Command;

    // The collector can append JVM context arguments after the test harness options.
    pub(super) const ARGS: [&str; 5] = [
        "--exact",
        "compiler::fixture",
        "--nocapture",
        "--quiet",
        "--",
    ];
    const RESPONSE: &str = "RIFT_COLLECT_TEST_RESPONSE";
    const FAIL: &str = "RIFT_COLLECT_TEST_FAIL";

    pub(super) fn launch(command: &mut Command, body: &str, fail: bool) {
        command
            .arg(std::env::current_exe().expect("test executable"))
            .args(ARGS)
            .env(RESPONSE, body)
            .env(FAIL, if fail { "1" } else { "0" });
    }

    #[test]
    fn fixture() {
        if !std::env::args_os()
            .skip(1)
            .take(ARGS.len())
            .eq(ARGS.map(OsStr::new))
        {
            return;
        }

        if let Ok(body) = std::env::var(RESPONSE) {
            let mut stdout = io::stdout().lock();
            // The terse harness writes an LF-only banner. End it as an ignored header.
            stdout.write_all(b": fixture\r\n").expect("fixture header");
            stdout
                .write_all(&Framing::frame(body.as_bytes()))
                .expect("compiler response");
            stdout.flush().expect("flush compiler response");
        }
        io::copy(&mut io::stdin().lock(), &mut io::sink()).expect("drain compiler input");
        std::process::exit(if std::env::var_os(FAIL).is_some_and(|fail| fail == "1") {
            3
        } else {
            0
        });
    }
}

const CAPTURE: rift_core::FileIdentity = rift_core::FileIdentity::Blob {
    id: rift_core::GitBlobId::from_bytes([0; 20]),
    length: 0,
};

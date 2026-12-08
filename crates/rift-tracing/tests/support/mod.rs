//! A test-owned OTLP receiver. Children configure exporters before starting any threads.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const CHILD: &str = "RIFT_TRACING_COLLECTOR_CHILD";

/// Returns true in the parent after the isolated test has completed successfully.
/// Each child owns its exporter configuration; no process-global environment mutation
/// or shared development collector participates in the assertion.
pub(crate) fn run(test: &str, expected: &[&str]) -> bool {
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("collector binds");
    let address = listener.local_addr().expect("collector address");
    let stopped = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&stopped);
    let receiver = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for connection in listener.incoming() {
            let stream = connection.expect("collector accepts");
            if stop.load(Ordering::Acquire) {
                break;
            }
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .expect("collector read bound");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).expect("request line");
            let request = line.clone();
            let mut length = None;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).expect("request header") > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = Some(value.trim().parse::<usize>().expect("body length"));
                }
            }
            let mut body = vec![0; length.expect("OTLP has a content length")];
            reader.read_exact(&mut body).expect("complete OTLP body");
            requests.push((request, body));
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .expect("acknowledge retained export");
        }
        requests
    });
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, "1")
        .env("OTEL_SDK_DISABLED", "false")
        .env("RIFT_OTLP_FILTER", "trace")
        .env_remove("RIFT_SCOPED_RECORDER_STREAM")
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", format!("http://{address}"))
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_COMPRESSION")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_COMPRESSION")
        .env_remove("OTEL_EXPORTER_OTLP_METRICS_COMPRESSION")
        .env_remove("OTEL_EXPORTER_OTLP_LOGS_COMPRESSION")
        .env_remove("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
        .env("OTEL_BSP_EXPORT_TIMEOUT", "30000")
        .env("OTEL_BLRP_EXPORT_TIMEOUT", "30000")
        .env("OTEL_METRIC_EXPORT_TIMEOUT", "30000")
        .env("OTEL_EXPORTER_OTLP_TIMEOUT", "30000")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT")
        .env_remove("OTEL_EXPORTER_OTLP_METRICS_TIMEOUT")
        .env_remove("OTEL_EXPORTER_OTLP_LOGS_TIMEOUT")
        .env("NEXTEST_ATTEMPT_ID", "rift-tracing-local-collector")
        .output()
        .expect("isolated test starts");
    stopped.store(true, Ordering::Release);
    drop(TcpStream::connect(address).expect("wake collector"));
    let requests = receiver.join().expect("collector joins");
    assert!(
        output.status.success(),
        "{test}: {}; stdout: {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for expected in expected {
        assert!(
            requests.iter().any(|(request, body)| {
                request.contains(expected)
                    || body
                        .windows(expected.len())
                        .any(|part| part == expected.as_bytes())
            }),
            "collector received {expected} from {test}"
        );
    }
    true
}

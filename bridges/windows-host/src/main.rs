//! Entry point of the Windows bridge.
//!
//! The process is started by the host daemon inside the interactive user
//! session and speaks the line oriented JSON IPC on stdin/stdout.

fn main() {
    #[cfg(windows)]
    {
        use std::io::Write as _;
        use std::sync::Arc;

        let mut stdout = openuu_windows_host::SharedWriter::new(std::io::stdout());
        let media_output = stdout.clone();
        let media_sink = Arc::new(move |event: &openuu_windows_capture::CaptureEvent| {
            let mut line = event.bridge_json().ok_or("failed to encode media event")?;
            line.push('\n');
            let mut output = media_output.clone();
            output
                .write_all(line.as_bytes())
                .and_then(|_| output.flush())
                .map_err(|err| err.to_string())
        });
        let mut platform = match openuu_windows_host::win::WindowsPlatform::new(media_sink) {
            Ok(platform) => platform,
            Err(err) => {
                eprintln!("openuu-bridge-host: {err}");
                std::process::exit(1);
            }
        };
        let stdin = std::io::stdin();
        if let Err(err) = openuu_windows_host::serve(&mut platform, stdin.lock(), &mut stdout) {
            eprintln!("openuu-bridge-host: {err}");
            std::process::exit(1);
        }
    }

    #[cfg(not(windows))]
    {
        eprintln!("openuu-bridge-host: this bridge only runs on Windows");
        std::process::exit(2);
    }
}

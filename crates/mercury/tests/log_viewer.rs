#![cfg(target_os = "macos")]

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn viewing_a_stopped_daemons_log_preserves_its_history() -> io::Result<()> {
    let home = std::env::temp_dir().join(format!("mercury-log-viewer-{}", std::process::id()));
    let dir = home.join("Library/Logs/mercury");
    fs::create_dir_all(&dir)?;
    let log = dir.join("mercury.log");
    let lock = log.with_added_extension("lock");
    let history = b"first record\nlast\n";
    let metadata = [0_u64.to_le_bytes(), 1024_u64.to_le_bytes()].concat();
    fs::write(&log, history)?;
    fs::write(&lock, &metadata)?;

    let mut viewer = Command::new(env!("CARGO_BIN_EXE_mercury"))
        .arg("logs")
        .env("HOME", &home)
        .env("FREDDIE_LOG_MAX_BYTES", "16")
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = BufReader::new(viewer.stdout.take().expect("stdout was piped"));
    let mut announcement = String::new();
    output.read_line(&mut announcement)?;
    viewer.kill()?;
    viewer.wait()?;
    let observed = fs::read(log)?;
    let observed_metadata = fs::read(lock)?;
    fs::remove_dir_all(home)?;

    assert!(announcement.contains("following"));
    assert_eq!(observed, history);
    assert_eq!(observed_metadata, metadata);
    Ok(())
}

#[test]
fn a_legacy_log_shows_its_last_fifty_complete_records_before_filtering_and_follows_new_writes()
-> io::Result<()> {
    let home = std::env::temp_dir().join(format!("mercury-legacy-backlog-{}", std::process::id()));
    let dir = home.join("Library/Logs/mercury");
    fs::create_dir_all(&dir)?;
    let log = dir.join("mercury.log");
    let mut writer = fs::File::create(&log)?;
    writer.write_all(b"\xff\nold record\n")?;
    writeln!(
        writer,
        r#"{{"pid":1,"timestamp":"","target":"mercury","level":"DEBUG"}}"#
    )?;
    let mut expected = vec!["x".repeat(9000)];
    expected.extend((0..48).map(|number| number.to_string()));
    for record in &expected {
        writeln!(writer, "{record}")?;
    }
    writer.write_all(b"unfinished")?;
    expected.push("unfinished record".to_owned());

    let mut viewer = Command::new(env!("CARGO_BIN_EXE_mercury"))
        .arg("logs")
        .env("HOME", &home)
        .stdout(Stdio::piped())
        .spawn()?;
    let output = BufReader::new(viewer.stdout.take().expect("stdout was piped"));
    let (send, receive) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in output.lines() {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let next = || {
        receive
            .recv_timeout(Duration::from_secs(10))
            .map_err(io::Error::other)?
    };
    let observed = (|| -> io::Result<_> {
        let announcement = next()?;
        let mut records = vec![next()?];
        writer.write_all(b" record\n")?;
        for _ in 1..expected.len() {
            records.push(next()?);
        }
        Ok((announcement, records))
    })();
    viewer.kill()?;
    viewer.wait()?;
    reader.join().expect("the stdout reader only sends lines");
    let files = fs::read_dir(&dir)?.count();
    fs::remove_dir_all(home)?;
    let (announcement, records) = observed?;
    assert!(announcement.contains("following"));
    assert_eq!(records, expected);
    assert_eq!(files, 1);
    Ok(())
}

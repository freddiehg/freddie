use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::num::NonZeroU64;
use std::ops::Range;
use std::path::{Path, PathBuf};

use freddie_single_instance::{Held, LockError};
use tracing_subscriber::fmt::MakeWriter;

const DEFAULT_LIMIT: u64 = 10_000_000;
const BACKLOG_LINES: usize = 50;
const READ_BYTES: usize = 8192;

pub(crate) struct LogFile {
    pub(crate) path: PathBuf,
    instance_lock: PathBuf,
    limit: u64,
}

pub(crate) fn log_file(instance: &crate::Instance) -> LogFile {
    LogFile {
        path: instance.log_file(),
        instance_lock: instance.lock_file().to_owned(),
        limit: configured_limit(std::env::var("FREDDIE_LOG_MAX_BYTES").ok().as_deref()),
    }
}

fn configured_limit(value: Option<&str>) -> u64 {
    value
        .and_then(|raw| raw.parse::<NonZeroU64>().ok())
        .map_or(DEFAULT_LIMIT, NonZeroU64::get)
}

// Serialize the claim and publication. A competing start can log before it
// tries to claim the instance, but only the owner can replace the limit.
pub(crate) fn claim_daemon(log: &LogFile) -> Result<freddie_single_instance::Instance, LockError> {
    let lock = lock(&log.path);
    let held = freddie_single_instance::acquire_at(&log.instance_lock)?;
    if let Err(error) = lock.and_then(|mut file| {
        file.seek(SeekFrom::Start(8))?;
        file.write_all(&log.limit.to_le_bytes())?;
        append_locked(&log.path, &mut file, log.limit, &[])
    }) {
        tracing::warn!(%error, "could not apply the daemon log limit");
    }
    Ok(held)
}

fn current_limit(log: &LogFile, lock: &mut File) -> io::Result<u64> {
    if lock.metadata()?.len() < 16 {
        return Ok(log.limit);
    }
    lock.seek(SeekFrom::Start(8))?;
    let mut bytes = [0; 8];
    lock.read_exact(&mut bytes)?;
    let shared = u64::from_le_bytes(bytes);
    if shared == log.limit
        || !matches!(
            freddie_single_instance::holder_at(&log.instance_lock),
            Ok(Held::Free)
        )
    {
        Ok(shared)
    } else {
        Ok(log.limit)
    }
}

impl<'a> MakeWriter<'a> for LogFile {
    type Writer = &'a Self;

    fn make_writer(&'a self) -> Self::Writer {
        self
    }
}

pub(crate) fn append_log(log: &LogFile, line: &[u8]) -> io::Result<()> {
    let mut lock = lock(&log.path)?;
    let limit = current_limit(log, &mut lock)?;
    append_locked(&log.path, &mut lock, limit, line)
}

fn append_locked(path: &Path, lock: &mut File, limit: u64, line: &[u8]) -> io::Result<()> {
    let mut file = File::options().create(true).append(true).open(path)?;
    let size = file.metadata()?.len();
    let line = if line.len() as u64 > limit { &[] } else { line };
    let room = limit - line.len() as u64;
    if size > room {
        compact(path, lock, size, room.min(limit / 2))?;
    }
    file.write_all(line)
}

impl Write for &LogFile {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        append_log(self, line)?;
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn compact(path: &Path, lock: &mut File, size: u64, keep: u64) -> io::Result<()> {
    let mut file = File::options().read(true).write(true).open(path)?;
    file.seek(SeekFrom::Start(size - keep - 1))?;
    let mut tail = Vec::new();
    (&mut file).take(keep + 1).read_to_end(&mut tail)?;
    let start = tail
        .iter()
        .position(|&b| b == b'\n')
        .map_or(tail.len(), |i| i + 1);
    let suffix = &tail[start..];
    let discarded = discarded_bytes(lock)?.wrapping_add(size - suffix.len() as u64);
    let retained = &suffix[..complete_len(suffix)];
    file.rewind()?;
    file.write_all(retained)?;
    file.set_len(retained.len() as u64)?;
    lock.rewind()?;
    lock.write_all(&discarded.to_le_bytes())
}

fn complete_len(bytes: &[u8]) -> usize {
    bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1)
}

// The daemon and its clients share the log. A follower needs the number of
// bytes removed even if the log grows past its old length between reads.
fn lock(path: &Path) -> io::Result<File> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_added_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn discarded_bytes(lock: &mut File) -> io::Result<u64> {
    if lock.metadata()?.len() == 0 {
        return Ok(0);
    }
    lock.rewind()?;
    let mut bytes = [0; 8];
    lock.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

#[derive(Clone, Copy, Default)]
pub(crate) struct LogCursor(Option<LogPosition>);

#[derive(Clone, Copy, Default)]
struct LogPosition {
    offset: u64,
    scanned: u64,
    discarded: u64,
}

pub(crate) fn read_log(cursor: &mut LogCursor, path: &Path) -> io::Result<String> {
    let lock_path = path.with_added_extension("lock");
    loop {
        match File::open(&lock_path) {
            Ok(mut lock) => {
                lock.lock_shared()?;
                return read_batch(cursor, path, discarded_bytes(&mut lock)?);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut legacy = *cursor;
                let batch = read_batch(&mut legacy, path, 0);
                // A writer that created the lock during this read may have compacted the file.
                if !lock_path.try_exists()? {
                    *cursor = legacy;
                    return batch;
                }
            }
            Err(e) => return Err(e),
        }
    }
}

fn read_batch(cursor: &mut LogCursor, path: &Path, discarded: u64) -> io::Result<String> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            cursor.0.get_or_insert_with(LogPosition::default);
            return Ok(String::new());
        }
        Err(e) => return Err(e),
    };
    let size = file.metadata()?.len();
    let (range, scanned) = if let Some(position) = cursor.0 {
        let offset = position.offset.saturating_sub(discarded);
        let start = if offset <= size { offset } else { 0 };
        let scanned = if position.discarded == discarded && position.scanned <= size {
            position.scanned
        } else {
            start
        };
        let end = next_batch_end(&mut file, scanned..size)?;
        (start..end.unwrap_or(start), end.unwrap_or(size))
    } else {
        (backlog(&mut file, size)?, size)
    };
    let mut batch = String::new();
    file.seek(SeekFrom::Start(range.start))?;
    file.take(range.end - range.start)
        .read_to_string(&mut batch)?;
    cursor.0 = Some(LogPosition {
        offset: discarded.wrapping_add(range.end),
        scanned,
        discarded,
    });
    Ok(batch)
}

fn block_len(remaining: u64) -> usize {
    usize::try_from(remaining)
        .unwrap_or(usize::MAX)
        .min(READ_BYTES)
}

fn backlog(file: &mut File, mut position: u64) -> io::Result<Range<u64>> {
    let mut block = [0; READ_BYTES];
    let mut lines = 0;
    let mut end = 0;
    while position > 0 {
        let len = block_len(position);
        let block_start = position - len as u64;
        file.seek(SeekFrom::Start(block_start))?;
        file.read_exact(&mut block[..len])?;
        for (index, &byte) in block[..len].iter().enumerate().rev() {
            if byte != b'\n' {
                continue;
            }
            let after = block_start + index as u64 + 1;
            end = end.max(after);
            if lines == BACKLOG_LINES {
                return Ok(after..end);
            }
            lines += 1;
        }
        position = block_start;
    }
    Ok(0..end)
}

fn next_batch_end(file: &mut File, scan: Range<u64>) -> io::Result<Option<u64>> {
    let mut block = [0; READ_BYTES];
    let mut position = scan.start;
    file.seek(SeekFrom::Start(position))?;
    while position < scan.end {
        let len = block_len(scan.end - position);
        file.read_exact(&mut block[..len])?;
        let complete = complete_len(&block[..len]);
        if complete > 0 {
            return Ok(Some(position + complete as u64));
        }
        position += len as u64;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_LIMIT, LogCursor, LogFile, append_log, claim_daemon, configured_limit, read_log,
    };
    use std::fs::{self, File};
    use std::io::{self, Write};

    const LIMIT: u64 = 40;

    fn log(name: &str) -> LogFile {
        let path = std::env::temp_dir().join(format!("freddie-{name}-{}.log", std::process::id()));
        LogFile {
            instance_lock: path.with_extension("lock"),
            path,
            limit: LIMIT,
        }
    }

    fn remove(log: &LogFile) -> io::Result<()> {
        fs::remove_file(&log.path)?;
        fs::remove_file(log.path.with_added_extension("lock"))
    }

    fn remove_daemon(log: &LogFile) -> io::Result<()> {
        fs::remove_file(&log.instance_lock)?;
        fs::remove_file(log.instance_lock.with_extension("pid"))?;
        fs::remove_file(log.instance_lock.with_extension("lock.waiters"))?;
        remove(log)
    }

    #[test]
    fn the_limit_is_a_positive_number_of_bytes() {
        assert_eq!(configured_limit(Some("12000000")), 12_000_000);
        for raw in [
            None,
            Some(""),
            Some("0"),
            Some("-1"),
            Some("10MB"),
            Some("18446744073709551616"),
        ] {
            assert_eq!(configured_limit(raw), DEFAULT_LIMIT);
        }
    }

    #[test]
    fn claiming_the_instance_enforces_the_limit_before_the_next_write() -> io::Result<()> {
        let mut log = log("claim");
        append_log(&log, b"{}\n{}\n")?;
        log.limit = 3;
        let held = claim_daemon(&log).expect("the test owns the instance");
        assert!(fs::metadata(&log.path)?.len() <= log.limit);
        drop(held);
        remove_daemon(&log)
    }

    #[test]
    fn only_the_running_daemon_sets_the_limit() -> io::Result<()> {
        let mut log = log("owner");
        let held = claim_daemon(&log).expect("the test owns the instance");
        log.limit = 3;
        append_log(&log, b"{}\n{}\n")?;
        append_log(&log, &[])?;
        assert!(claim_daemon(&log).is_err());
        append_log(&log, b"{}\n")?;
        assert_eq!(fs::read(&log.path)?, b"{}\n{}\n{}\n");
        log.limit = 100;
        append_log(&log, &[b'x'; 41])?;
        assert_eq!(fs::read(&log.path)?, b"{}\n{}\n{}\n");
        drop(held);
        log.limit = 3;
        append_log(&log, b"{}\n")?;
        assert_eq!(fs::read(&log.path)?, b"{}\n");
        remove_daemon(&log)
    }

    #[test]
    fn compaction_keeps_at_most_half_the_configured_limit() -> io::Result<()> {
        let mut log = log("half");
        log.limit = 12;
        append_log(&log, b"{}\n{}\n{}\n{}\n")?;
        append_log(&log, b"{}\n")?;
        assert_eq!(fs::read(&log.path)?, b"{}\n{}\n{}\n");
        remove(&log)
    }

    #[test]
    fn a_follower_reads_the_first_record_after_the_log_fills() -> io::Result<()> {
        let log = log("follow");
        let mut cursor = LogCursor::default();
        File::create(&log.path)?.set_len(LIMIT - 4)?;
        (&log).write_all(b"\n")?;
        read_log(&mut cursor, &log.path)?;
        (&log).write_all(b"{}\n")?;
        assert_eq!(read_log(&mut cursor, &log.path)?, "{}\n");
        assert_eq!(fs::metadata(&log.path)?.len(), LIMIT);
        (&log).write_all(b"{\"pid\":1}\n")?;
        assert_eq!(fs::read(&log.path)?, b"{}\n{\"pid\":1}\n");
        assert_eq!(read_log(&mut cursor, &log.path)?, "{\"pid\":1}\n");
        assert!(read_log(&mut cursor, &log.path)?.is_empty());
        remove(&log)
    }

    #[test]
    fn a_partial_record_is_discarded_without_replaying_complete_records() -> io::Result<()> {
        let log = log("partial");
        File::create(&log.path)?.set_len(LIMIT - 5)?;
        (&log).write_all(b"\n")?;
        let mut cursor = LogCursor::default();
        read_log(&mut cursor, &log.path)?;
        (&log).write_all(b"{}\n{")?;
        assert_eq!(read_log(&mut cursor, &log.path)?, "{}\n");
        (&log).write_all(b"{\"pid\":2}\n")?;
        assert_eq!(fs::read(&log.path)?, b"{}\n{\"pid\":2}\n");
        assert_eq!(read_log(&mut cursor, &log.path)?, "{\"pid\":2}\n");
        remove(&log)
    }

    #[test]
    fn a_follower_behind_the_cut_reads_every_retained_record() -> io::Result<()> {
        let log = log("behind");
        let mut cursor = LogCursor::default();
        (&log).write_all(b"{}\n")?;
        assert_eq!(read_log(&mut cursor, &log.path)?, "{}\n");
        File::options()
            .write(true)
            .open(&log.path)?
            .set_len(LIMIT - 4)?;
        (&log).write_all(b"\n{}\n")?;
        (&log).write_all(b"{\"pid\":2}\n")?;
        assert_eq!(read_log(&mut cursor, &log.path)?, "{}\n{\"pid\":2}\n");
        remove(&log)
    }

    #[test]
    fn opening_an_old_unbounded_log_keeps_the_most_recent_record() -> io::Result<()> {
        let log = log("legacy");
        File::create(&log.path)?.set_len(LIMIT * 2)?;
        File::options()
            .append(true)
            .open(&log.path)?
            .write_all(b"\n{}\n")?;
        append_log(&log, &[])?;
        assert_eq!(fs::read(&log.path)?, b"{}\n");
        remove(&log)
    }

    #[test]
    fn an_oversized_record_leaves_the_existing_log_intact() -> io::Result<()> {
        let log = log("oversized");
        (&log).write_all(b"{}\n")?;
        (&log).write_all(&[b'x'; 41])?;
        assert_eq!(fs::read(&log.path)?, b"{}\n");
        remove(&log)
    }

    #[test]
    fn writers_share_one_limit() -> io::Result<()> {
        let log = log("writers");
        File::create(&log.path)?.set_len(LIMIT - 11)?;
        (&log).write_all(b"\n")?;
        std::thread::scope(|scope| {
            let log = &log;
            for line in [b"{\"pid\":1}\n", b"{\"pid\":2}\n"] {
                scope.spawn(move || {
                    append_log(log, line).expect("writing a test record");
                });
            }
        });
        let records = fs::read_to_string(&log.path)?;
        let mut lines: Vec<_> = records.lines().collect();
        lines.sort_unstable();
        assert_eq!(lines, [r#"{"pid":1}"#, r#"{"pid":2}"#]);
        remove(&log)
    }
}

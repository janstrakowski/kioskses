use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

use crate::session::SessionPaths;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone)]
pub struct LogLine {
    pub stream: StreamKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy)]
struct IndexEntry {
    stream: StreamKind,
    offset: u64,
    len: usize,
}

#[derive(Debug, Default, Clone, Copy)]
struct PartialLines {
    stdout: Option<usize>,
    stderr: Option<usize>,
}

impl PartialLines {
    fn get(&self, stream: StreamKind) -> Option<usize> {
        match stream {
            StreamKind::Stdout => self.stdout,
            StreamKind::Stderr => self.stderr,
        }
    }

    fn set(&mut self, stream: StreamKind, idx: Option<usize>) {
        match stream {
            StreamKind::Stdout => self.stdout = idx,
            StreamKind::Stderr => self.stderr = idx,
        }
    }

    fn shift_by(&mut self, delta: usize) {
        if let Some(ref mut i) = self.stdout {
            *i += delta;
        }
        if let Some(ref mut i) = self.stderr {
            *i += delta;
        }
    }
}

pub struct LogReader {
    paths: SessionPaths,
    index_pos: u64,
    entries: Vec<IndexEntry>,
    loaded_start_entry: usize,
    pub lines: Vec<LogLine>,
    /// Per-stream index of an unfinished line (one without a trailing `\n` yet).
    partials: PartialLines,
    fallback_mode: bool,
}

impl LogReader {
    pub fn open(paths: SessionPaths) -> io::Result<Self> {
        let mut reader = Self {
            paths,
            index_pos: 0,
            entries: Vec::new(),
            loaded_start_entry: 0,
            lines: Vec::new(),
            partials: PartialLines::default(),
            fallback_mode: false,
        };
        reader.sync_index()?;
        if reader.entries.is_empty() {
            let stdout_len = file_len(&reader.paths.stdout_log);
            let stderr_len = file_len(&reader.paths.stderr_log);
            if stdout_len > 0 || stderr_len > 0 {
                reader.fallback_mode = true;
            }
        }
        Ok(reader)
    }

    pub fn has_more_before(&self) -> bool {
        !self.fallback_mode && self.loaded_start_entry > 0
    }

    fn sync_index(&mut self) -> io::Result<usize> {
        let mut file = match OpenOptions::new().read(true).open(&self.paths.index_log) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let len = file.metadata()?.len();
        if len < self.index_pos {
            // File was truncated/rotated.
            self.index_pos = 0;
            self.entries.clear();
            self.loaded_start_entry = 0;
            self.lines.clear();
            self.partials = PartialLines::default();
        }
        if len == self.index_pos {
            return Ok(0);
        }

        file.seek(SeekFrom::Start(self.index_pos))?;
        let mut buf_reader = BufReader::new(file);
        let mut line = String::new();
        let mut added = 0;

        loop {
            line.clear();
            let pos_before = self.index_pos;
            let n = buf_reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            if !line.ends_with('\n') {
                // Incomplete index line; wait until next poll.
                self.index_pos = pos_before;
                break;
            }
            self.index_pos += n as u64;
            if let Some(entry) = parse_index_entry(&line) {
                self.entries.push(entry);
                added += 1;
            }
        }

        Ok(added)
    }

    fn read_entry_bytes(&self, entry: IndexEntry) -> io::Result<Vec<u8>> {
        let path = match entry.stream {
            StreamKind::Stdout => &self.paths.stdout_log,
            StreamKind::Stderr => &self.paths.stderr_log,
        };
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(entry.offset))?;
        let mut buf = vec![0u8; entry.len];
        file.read_exact(&mut buf)?;
        Ok(buf)
    }

    /// Load enough lines from the end of stdout/stderr to fill the initial screen.
    pub fn load_tail(&mut self, min_lines: usize) -> io::Result<()> {
        if self.fallback_mode {
            self.lines.clear();
            self.partials = PartialLines::default();
            for (stream, path) in [
                (StreamKind::Stdout, &self.paths.stdout_log),
                (StreamKind::Stderr, &self.paths.stderr_log),
            ] {
                if let Ok(bytes) = std::fs::read(path) {
                    append_bytes_to_lines(&mut self.lines, &mut self.partials, stream, &bytes);
                }
            }
            return Ok(());
        }

        let total = self.entries.len();
        if total == 0 {
            self.loaded_start_entry = 0;
            return Ok(());
        }

        let mut start = total;
        let mut line_count = 0usize;
        while start > 0 && line_count < min_lines {
            start -= 1;
            let entry = self.entries[start];
            if let Ok(bytes) = self.read_entry_bytes(entry) {
                line_count += bytes.iter().filter(|&&b| b == b'\n').count().max(1);
            }
        }

        self.loaded_start_entry = start;
        self.lines.clear();
        self.partials = PartialLines::default();

        let mut stdout_file = OpenOptions::new().read(true).open(&self.paths.stdout_log).ok();
        let mut stderr_file = OpenOptions::new().read(true).open(&self.paths.stderr_log).ok();

        for i in start..total {
            let entry = self.entries[i];
            if let Some(bytes) = read_with_handles(entry, &mut stdout_file, &mut stderr_file) {
                append_bytes_to_lines(&mut self.lines, &mut self.partials, entry.stream, &bytes);
            }
        }

        Ok(())
    }

    /// Load additional earlier lines when scrolling near the top.
    /// Returns the number of lines prepended to `self.lines`.
    pub fn load_more_before(&mut self, min_lines: usize) -> io::Result<usize> {
        if self.fallback_mode || self.loaded_start_entry == 0 {
            return Ok(0);
        }

        let end = self.loaded_start_entry;
        let mut start = end;
        let mut line_count = 0usize;

        while start > 0 && line_count < min_lines {
            start -= 1;
            let entry = self.entries[start];
            if let Ok(bytes) = self.read_entry_bytes(entry) {
                line_count += bytes.iter().filter(|&&b| b == b'\n').count().max(1);
            }
        }

        let mut stdout_file = OpenOptions::new().read(true).open(&self.paths.stdout_log).ok();
        let mut stderr_file = OpenOptions::new().read(true).open(&self.paths.stderr_log).ok();

        let mut older_lines = Vec::new();
        let mut older_partials = PartialLines::default();
        for i in start..end {
            let entry = self.entries[i];
            if let Some(bytes) = read_with_handles(entry, &mut stdout_file, &mut stderr_file) {
                append_bytes_to_lines(&mut older_lines, &mut older_partials, entry.stream, &bytes);
            }
        }

        let prepended = older_lines.len();
        self.partials.shift_by(prepended);
        older_lines.append(&mut self.lines);
        self.lines = older_lines;
        self.loaded_start_entry = start;

        Ok(prepended)
    }

    /// Poll for newly logged stdout/stderr data. Returns true if new output was appended.
    pub fn poll_new(&mut self) -> io::Result<bool> {
        let prev_len = self.entries.len();
        let added = self.sync_index()?;
        if added == 0 {
            return Ok(false);
        }

        // If we were in fallback mode before daemon wrote any index entries, switch over.
        if self.fallback_mode {
            self.fallback_mode = false;
            self.loaded_start_entry = 0;
            self.lines.clear();
            self.partials = PartialLines::default();
            let mut stdout_file = OpenOptions::new().read(true).open(&self.paths.stdout_log).ok();
            let mut stderr_file = OpenOptions::new().read(true).open(&self.paths.stderr_log).ok();
            for i in 0..self.entries.len() {
                let entry = self.entries[i];
                if let Some(bytes) = read_with_handles(entry, &mut stdout_file, &mut stderr_file) {
                    append_bytes_to_lines(
                        &mut self.lines,
                        &mut self.partials,
                        entry.stream,
                        &bytes,
                    );
                }
            }
            return Ok(true);
        }

        let mut stdout_file = OpenOptions::new().read(true).open(&self.paths.stdout_log).ok();
        let mut stderr_file = OpenOptions::new().read(true).open(&self.paths.stderr_log).ok();

        for i in prev_len..self.entries.len() {
            let entry = self.entries[i];
            if let Some(bytes) = read_with_handles(entry, &mut stdout_file, &mut stderr_file) {
                append_bytes_to_lines(&mut self.lines, &mut self.partials, entry.stream, &bytes);
            }
        }

        Ok(true)
    }
}

fn file_len(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn parse_index_entry(line: &str) -> Option<IndexEntry> {
    let mut parts = line.split_whitespace();
    let stream = match parts.next()? {
        "O" => StreamKind::Stdout,
        "E" => StreamKind::Stderr,
        _ => return None,
    };
    let offset = parts.next()?.parse::<u64>().ok()?;
    let len = parts.next()?.parse::<usize>().ok()?;
    Some(IndexEntry {
        stream,
        offset,
        len,
    })
}

fn read_with_handles(
    entry: IndexEntry,
    stdout_file: &mut Option<File>,
    stderr_file: &mut Option<File>,
) -> Option<Vec<u8>> {
    let file = match entry.stream {
        StreamKind::Stdout => stdout_file.as_mut()?,
        StreamKind::Stderr => stderr_file.as_mut()?,
    };
    file.seek(SeekFrom::Start(entry.offset)).ok()?;
    let mut buf = vec![0u8; entry.len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn append_bytes_to_lines(
    lines: &mut Vec<LogLine>,
    partials: &mut PartialLines,
    stream: StreamKind,
    bytes: &[u8],
) {
    let text = String::from_utf8_lossy(bytes);
    let mut segments = text.split('\n').peekable();

    while let Some(seg) = segments.next() {
        let has_newline = segments.peek().is_some();

        if let Some(idx) = partials.get(stream) {
            if let Some(existing) = lines.get_mut(idx) {
                existing.text.push_str(seg);
            }
            if has_newline {
                partials.set(stream, None);
            }
        } else if !has_newline && seg.is_empty() {
            // Trailing empty segment after a final '\n' — nothing to push.
            partials.set(stream, None);
        } else {
            let idx = lines.len();
            lines.push(LogLine {
                stream,
                text: seg.to_string(),
            });
            partials.set(stream, if has_newline { None } else { Some(idx) });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_session_dir(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("kioskses_test_{name}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn recovers_heavily_interleaved_stdout_and_stderr_across_paging() {
        let dir = temp_session_dir("interleaved");
        let paths = SessionPaths::new(&dir);

        let mut stdout_f = File::create(&paths.stdout_log).unwrap();
        let mut stderr_f = File::create(&paths.stderr_log).unwrap();
        let mut index_f = File::create(&paths.index_log).unwrap();

        let mut out_off = 0u64;
        let mut err_off = 0u64;
        let mut expected_out = Vec::new();
        let mut expected_err = Vec::new();

        // Heavily interleave 500 stdout and 500 stderr lines, splitting chunks across odd boundaries.
        for i in 0..500 {
            let out_line = format!("\x1b[32m[OUT:{i:04}]\x1b[0m payload-{i}");
            let out_bytes = format!("{out_line}\n").into_bytes();
            let err_line = format!("\x1b[31m[ERR:{i:04}]\x1b[0m error-{i}");
            let err_bytes = format!("{err_line}\n").into_bytes();

            stdout_f.write_all(&out_bytes).unwrap();
            writeln!(index_f, "O {out_off} {}", out_bytes.len()).unwrap();
            out_off += out_bytes.len() as u64;
            expected_out.push(out_line);

            stderr_f.write_all(&err_bytes).unwrap();
            writeln!(index_f, "E {err_off} {}", err_bytes.len()).unwrap();
            err_off += err_bytes.len() as u64;
            expected_err.push(err_line);
        }
        drop(stdout_f);
        drop(stderr_f);
        drop(index_f);

        // Start with a small tail load and page all the way back to the beginning.
        let mut reader = LogReader::open(paths).unwrap();
        reader.load_tail(25).unwrap();
        assert!(reader.lines.len() >= 25);
        while reader.has_more_before() {
            let added = reader.load_more_before(37).unwrap();
            assert!(added > 0);
        }

        let got_out: Vec<String> = reader
            .lines
            .iter()
            .filter(|l| l.stream == StreamKind::Stdout)
            .map(|l| l.text.clone())
            .collect();
        let got_err: Vec<String> = reader
            .lines
            .iter()
            .filter(|l| l.stream == StreamKind::Stderr)
            .map(|l| l.text.clone())
            .collect();

        assert_eq!(got_out, expected_out);
        assert_eq!(got_err, expected_err);
        assert_eq!(reader.lines.len(), 1000);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recovers_exact_lines_when_chunk_splits_mid_line() {
        let dir = temp_session_dir("midline");
        let paths = SessionPaths::new(&dir);

        let mut stdout_f = File::create(&paths.stdout_log).unwrap();
        let mut stderr_f = File::create(&paths.stderr_log).unwrap();
        let mut index_f = File::create(&paths.index_log).unwrap();

        // Split one stdout line across two chunks while stderr writes in between.
        stdout_f.write_all(b"hello ").unwrap();
        writeln!(index_f, "O 0 6").unwrap();

        stderr_f.write_all(b"oops\n").unwrap();
        writeln!(index_f, "E 0 5").unwrap();

        stdout_f.write_all(b"world\n").unwrap();
        writeln!(index_f, "O 6 6").unwrap();

        drop(stdout_f);
        drop(stderr_f);
        drop(index_f);

        let mut reader = LogReader::open(paths).unwrap();
        reader.load_tail(10).unwrap();

        let got_out: Vec<String> = reader
            .lines
            .iter()
            .filter(|l| l.stream == StreamKind::Stdout)
            .map(|l| l.text.clone())
            .collect();
        let got_err: Vec<String> = reader
            .lines
            .iter()
            .filter(|l| l.stream == StreamKind::Stderr)
            .map(|l| l.text.clone())
            .collect();

        assert_eq!(got_out, vec!["hello world"]);
        assert_eq!(got_err, vec!["oops"]);

        fs::remove_dir_all(&dir).unwrap();
    }
}

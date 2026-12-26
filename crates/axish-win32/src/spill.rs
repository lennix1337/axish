use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default in-memory threshold before spilling to a temporary file (64 KiB).
pub const DEFAULT_SPILL_RAM_THRESHOLD: usize = 64 * 1024;

/// Bounded write buffer size for spilled temporary files (64 KiB).
pub(crate) const SPILL_WRITE_BUF_CAPACITY: usize = 64 * 1024;

/// Foreground capture keeps every byte: a pipeline, a substitution or a redirect must never
/// receive cut data with exit code 0.
pub const DEFAULT_SPILL_MAX_BYTES: u64 = u64::MAX;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// RAII temporary file that closes its handle before deleting itself from disk,
/// ensuring cleanup succeeds on Windows as well as Unix on completion, yield,
/// timeout, cancellation, or panic.
#[derive(Debug)]
pub(crate) struct TempSpillFile {
    writer: Option<BufWriter<File>>,
    path: PathBuf,
}

impl TempSpillFile {
    pub(crate) fn create(prefix: &str) -> io::Result<Self> {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();

        let mut last_err = None;
        for _ in 0..32 {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("{prefix}-{pid}-{nanos:x}-{seq:x}.tmp"));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    return Ok(Self {
                        writer: Some(BufWriter::with_capacity(SPILL_WRITE_BUF_CAPACITY, file)),
                        path,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    last_err = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("failed to create unique spill file")))
    }

    pub(crate) fn writer_mut(&mut self) -> &mut BufWriter<File> {
        self.writer
            .as_mut()
            .expect("TempSpillFile handle is open until Drop")
    }

    pub(crate) fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.writer_mut().write_all(data)
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.writer_mut().flush()
    }

    pub(crate) fn flush_and_file_mut(&mut self) -> io::Result<&mut File> {
        let writer = self.writer_mut();
        writer.flush()?;
        Ok(writer.get_mut())
    }

    pub(crate) fn file_mut_unflushed(&mut self) -> &mut File {
        self.writer_mut().get_mut()
    }

    pub(crate) fn buffered_bytes(&self) -> &[u8] {
        self.writer
            .as_ref()
            .expect("TempSpillFile handle is open until Drop")
            .buffer()
    }

    #[cfg(test)]
    pub(crate) fn set_writer_for_test(&mut self, writer: BufWriter<File>) {
        self.writer = Some(writer);
    }

    #[allow(dead_code)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempSpillFile {
    fn drop(&mut self) {
        // Close the file handle before unlinking so Windows does not fail with sharing violation.
        drop(self.writer.take());
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Debug)]
enum SpillBacking {
    Memory(Vec<u8>),
    File(TempSpillFile),
}

/// Bounded foreground output capture sink.
///
/// Stores up to `ram_threshold` bytes (default 64 KiB) strictly in memory with zero disk I/O.
/// Once exceeded, spills to a temporary file on disk capped at `max_bytes` (default 64 MiB).
/// Writes past `max_bytes` are silently discarded (counted in `dropped_bytes`) while still
/// returning `Ok(buf.len())` so pipe reader threads always drain child processes to EOF.
#[derive(Debug)]
pub struct SpillBuffer {
    backing: SpillBacking,
    /// Total bytes written into `backing` (including any stripped leading bytes).
    raw_len: u64,
    /// Leading bytes logically skipped (for O(1) `strip_leading_byte` even after spilling).
    start_offset: u64,
    /// Bytes discarded after hitting `max_bytes` or if temp file creation failed.
    dropped_bytes: u64,
    ram_threshold: usize,
    max_bytes: u64,
    /// True when the underlying `File` cursor is already positioned at EOF.
    seek_at_end: bool,
    /// Set if the temporary spill file failed; the buffer then stays in memory.
    disk_failed: bool,
}

impl SpillBuffer {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_SPILL_RAM_THRESHOLD, DEFAULT_SPILL_MAX_BYTES)
    }

    pub fn with_limits(ram_threshold: usize, max_bytes: u64) -> Self {
        Self {
            backing: SpillBacking::Memory(Vec::new()),
            raw_len: 0,
            start_offset: 0,
            dropped_bytes: 0,
            ram_threshold,
            max_bytes,
            seek_at_end: true,
            disk_failed: false,
        }
    }

    pub fn from_vec(data: Vec<u8>) -> Self {
        if data.len() <= DEFAULT_SPILL_RAM_THRESHOLD
            && (data.len() as u64) <= DEFAULT_SPILL_MAX_BYTES
        {
            let raw_len = data.len() as u64;
            Self {
                backing: SpillBacking::Memory(data),
                raw_len,
                start_offset: 0,
                dropped_bytes: 0,
                ram_threshold: DEFAULT_SPILL_RAM_THRESHOLD,
                max_bytes: DEFAULT_SPILL_MAX_BYTES,
                seek_at_end: true,
                disk_failed: false,
            }
        } else {
            let mut buf = Self::new();
            buf.write_bytes(&data);
            buf
        }
    }

    /// Logical number of retained bytes available to read.
    pub fn len(&self) -> u64 {
        self.raw_len.saturating_sub(self.start_offset)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_spilled(&self) -> bool {
        matches!(self.backing, SpillBacking::File(_))
    }

    /// Number of payload bytes currently buffered in RAM.
    pub fn in_memory_bytes(&self) -> usize {
        match &self.backing {
            SpillBacking::Memory(v) => v.len(),
            SpillBacking::File(_) => 0,
        }
    }

    /// Number of bytes discarded after reaching `max_bytes`, or lost with an unreadable spill file.
    pub fn dropped_bytes(&self) -> u64 {
        self.dropped_bytes
    }

    /// Returns the retained bytes as a slice if still in memory, or `None` if spilled to disk.
    pub fn as_slice(&self) -> Option<&[u8]> {
        match &self.backing {
            SpillBacking::Memory(v) => Some(&v[self.start_offset as usize..]),
            SpillBacking::File(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn spill_path(&self) -> Option<&Path> {
        match &self.backing {
            SpillBacking::Memory(_) => None,
            SpillBacking::File(tmp) => Some(tmp.path()),
        }
    }

    /// Appends `data` to the buffer, spilling to disk if `ram_threshold` is exceeded
    /// and discarding bytes beyond `max_bytes`. When the disk fails, the data stays in memory.
    pub fn write_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.raw_len >= self.max_bytes {
            self.dropped_bytes = self.dropped_bytes.saturating_add(data.len() as u64);
            return;
        }

        let remaining = usize::try_from(self.max_bytes - self.raw_len).unwrap_or(usize::MAX);
        let take = data.len().min(remaining);
        let overflow = data.len() - take;
        if overflow > 0 {
            self.dropped_bytes = self.dropped_bytes.saturating_add(overflow as u64);
        }
        let slice = &data[..take];
        if slice.is_empty() {
            return;
        }

        if let SpillBacking::File(tmp) = &mut self.backing {
            let at_end =
                self.seek_at_end || tmp.writer_mut().seek(SeekFrom::Start(self.raw_len)).is_ok();
            if at_end && tmp.write_all(slice).is_ok() {
                self.raw_len += slice.len() as u64;
                self.seek_at_end = true;
                return;
            }
            self.return_to_memory();
        }

        let SpillBacking::Memory(mem) = &mut self.backing else {
            return;
        };
        if !self.disk_failed && mem.len().saturating_add(slice.len()) > self.ram_threshold {
            let spilled = TempSpillFile::create("axish-spill").and_then(|mut tmp| {
                tmp.write_all(mem)?;
                tmp.write_all(slice)?;
                Ok(tmp)
            });
            if let Ok(tmp) = spilled {
                self.backing = SpillBacking::File(tmp);
                self.raw_len += slice.len() as u64;
                self.seek_at_end = true;
                return;
            }
            self.disk_failed = true;
        }
        mem.extend_from_slice(slice);
        self.raw_len += slice.len() as u64;
    }

    /// Moves the retained bytes of a failed spill file back to memory, preserving both
    /// already-flushed disk bytes and any remaining bytes in the write buffer.
    fn return_to_memory(&mut self) {
        self.disk_failed = true;
        let SpillBacking::File(tmp) = &mut self.backing else {
            return;
        };
        let buffered = tmp.buffered_bytes().to_vec();
        let f = tmp.file_mut_unflushed();
        let mut mem = Vec::new();
        let _ = f
            .seek(SeekFrom::Start(0))
            .and_then(|_| f.take(self.raw_len).read_to_end(&mut mem));
        let remaining = usize::try_from(self.raw_len)
            .unwrap_or(usize::MAX)
            .saturating_sub(mem.len());
        mem.extend_from_slice(&buffered[..buffered.len().min(remaining)]);
        self.dropped_bytes += self.raw_len - mem.len() as u64;
        self.raw_len = mem.len() as u64;
        self.start_offset = self.start_offset.min(self.raw_len);
        self.backing = SpillBacking::Memory(mem);
    }

    /// Inserts `data` at logical byte `offset` if still in memory and within `ram_threshold`,
    /// otherwise appends `data` to the end.
    pub fn insert_or_append(&mut self, offset: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let SpillBacking::Memory(mem) = &mut self.backing {
            let abs = self.start_offset.saturating_add(offset) as usize;
            if abs <= mem.len()
                && mem.len().saturating_add(data.len()) <= self.ram_threshold
                && self.raw_len.saturating_add(data.len() as u64) <= self.max_bytes
            {
                mem.splice(abs..abs, data.iter().copied());
                self.raw_len += data.len() as u64;
                return;
            }
        }
        self.write_bytes(data);
    }

    /// Drains `reader` in 8 KiB chunks until EOF, continuing to drain even after `max_bytes`
    /// is reached so child processes never deadlock on full pipes.
    pub fn drain_reader<R: Read>(&mut self, mut reader: R) -> io::Result<u64> {
        let mut buf = [0u8; 8192];
        let mut total_read = 0u64;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.write_bytes(&buf[..n]);
                    total_read += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(total_read)
    }

    /// Removes a single leading byte if it matches `expected`. Works in O(1) even when spilled.
    pub fn strip_leading_byte(&mut self, expected: u8) -> bool {
        if self.is_empty() {
            return false;
        }
        match &mut self.backing {
            SpillBacking::Memory(mem) => {
                let idx = self.start_offset as usize;
                if mem.get(idx) == Some(&expected) {
                    self.start_offset += 1;
                    true
                } else {
                    false
                }
            }
            SpillBacking::File(tmp) => {
                let Ok(f) = tmp.flush_and_file_mut() else {
                    self.return_to_memory();
                    return self.strip_leading_byte(expected);
                };
                self.seek_at_end = false;
                if f.seek(SeekFrom::Start(self.start_offset)).is_err() {
                    return false;
                }
                let mut b = [0u8; 1];
                if f.read_exact(&mut b).is_ok() && b[0] == expected {
                    self.start_offset += 1;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Opens a streaming `BufRead` view over all retained bytes without loading spilled data into RAM.
    pub fn reader(&mut self) -> io::Result<SpillReader<'_>> {
        if let SpillBacking::File(tmp) = &mut self.backing {
            if tmp.flush().is_err() {
                self.return_to_memory();
            }
        }
        match &mut self.backing {
            SpillBacking::Memory(mem) => {
                let start = (self.start_offset as usize).min(mem.len());
                Ok(SpillReader::Memory(Cursor::new(&mem[start..])))
            }
            SpillBacking::File(tmp) => {
                self.seek_at_end = false;
                let f = tmp.file_mut_unflushed();
                f.seek(SeekFrom::Start(self.start_offset))?;
                Ok(SpillReader::File(BufReader::with_capacity(8192, f)))
            }
        }
    }

    /// Streams all retained bytes into `dst` using an 8 KiB stack buffer.
    pub fn copy_to<W: Write>(&mut self, dst: &mut W) -> io::Result<u64> {
        let mut r = self.reader()?;
        io::copy(&mut r, dst)
    }

    /// Streams up to `max_bytes` retained bytes into `dst` using an 8 KiB stack buffer.
    pub fn copy_to_capped<W: Write>(&mut self, dst: &mut W, max_bytes: u64) -> io::Result<u64> {
        if max_bytes == 0 || self.is_empty() {
            return Ok(0);
        }
        let r = self.reader()?;
        let mut limited = r.take(max_bytes);
        io::copy(&mut limited, dst)
    }

    /// Reads all retained bytes into a `Vec<u8>`. Intended for small outputs, raw mode, or tests.
    pub fn to_vec(&mut self) -> Vec<u8> {
        if let Some(slice) = self.as_slice() {
            return slice.to_vec();
        }
        let mut out = Vec::with_capacity(self.len().min(1024 * 1024) as usize);
        if let Ok(mut r) = self.reader() {
            let _ = r.read_to_end(&mut out);
        }
        out
    }

    /// Reads up to `max_bytes` retained bytes into a `Vec<u8>`.
    pub fn to_vec_capped(&mut self, max_bytes: usize) -> Vec<u8> {
        if let Some(slice) = self.as_slice() {
            return slice[..slice.len().min(max_bytes)].to_vec();
        }
        let mut out = Vec::with_capacity(self.len().min(max_bytes as u64) as usize);
        if let Ok(r) = self.reader() {
            let _ = r.take(max_bytes as u64).read_to_end(&mut out);
        }
        out
    }

    /// Converts retained bytes to a lossy UTF-8 `String` (bounded by `max_bytes`).
    pub fn to_string_lossy(&mut self) -> String {
        if let Some(slice) = self.as_slice() {
            return String::from_utf8_lossy(slice).into_owned();
        }
        let bytes = self.to_vec();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Converts up to `max_bytes` retained bytes to a lossy UTF-8 `String`.
    pub fn to_string_lossy_capped(&mut self, max_bytes: usize) -> String {
        if let Some(slice) = self.as_slice() {
            let take = slice.len().min(max_bytes);
            return String::from_utf8_lossy(&slice[..take]).into_owned();
        }
        let bytes = self.to_vec_capped(max_bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl Default for SpillBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl From<Vec<u8>> for SpillBuffer {
    fn from(v: Vec<u8>) -> Self {
        Self::from_vec(v)
    }
}

impl From<String> for SpillBuffer {
    fn from(s: String) -> Self {
        Self::from_vec(s.into_bytes())
    }
}

impl Write for SpillBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let SpillBacking::File(tmp) = &mut self.backing {
            if tmp.flush().is_err() {
                self.return_to_memory();
            }
        }
        Ok(())
    }
}

/// Streaming `Read` + `BufRead` adapter over a [`SpillBuffer`].
pub enum SpillReader<'a> {
    Memory(Cursor<&'a [u8]>),
    File(BufReader<&'a mut File>),
}

impl Read for SpillReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Memory(c) => c.read(buf),
            Self::File(r) => r.read(buf),
        }
    }
}

impl BufRead for SpillReader<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        match self {
            Self::Memory(c) => c.fill_buf(),
            Self::File(r) => r.fill_buf(),
        }
    }

    fn consume(&mut self, amt: usize) {
        match self {
            Self::Memory(c) => c.consume(amt),
            Self::File(r) => r.consume(amt),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_spill_file_keeps_every_byte_in_memory() {
        let mut buf = SpillBuffer::with_limits(16, u64::MAX);
        buf.write_bytes(&[b'a'; 32]);
        let path = buf.spill_path().unwrap().to_path_buf();
        // Flush existing bytes, then swap in a small read-only BufWriter so the next write fails.
        if let SpillBacking::File(tmp) = &mut buf.backing {
            tmp.flush().unwrap();
            tmp.set_writer_for_test(BufWriter::with_capacity(16, File::open(&path).unwrap()));
        }
        buf.write_bytes(&[b'b'; 32]);
        buf.write_bytes(b"c");
        let expected = [&[b'a'; 32][..], &[b'b'; 32][..], b"c"].concat();
        assert_eq!(buf.to_vec(), expected);
        assert_eq!(buf.dropped_bytes(), 0);
        assert!(!path.exists());
    }

    #[test]
    fn disk_failure_recovery_preserves_flushed_and_unflushed_bytes() {
        let mut buf = SpillBuffer::with_limits(16, u64::MAX);
        buf.write_bytes(&[b'a'; 32]);
        let path = buf.spill_path().unwrap().to_path_buf();
        if let SpillBacking::File(tmp) = &mut buf.backing {
            tmp.flush().unwrap();
            tmp.set_writer_for_test(BufWriter::with_capacity(64, File::open(&path).unwrap()));
        }
        // Fits inside the 64-byte BufWriter without flushing to the read-only File.
        buf.write_bytes(&[b'b'; 32]);
        assert!(buf.is_spilled());
        // Exceeds buffer capacity, triggering a flush to the read-only File and recovery.
        buf.write_bytes(&[b'c'; 64]);
        buf.write_bytes(b"d");

        assert!(!buf.is_spilled());
        let expected = [&[b'a'; 32][..], &[b'b'; 32][..], &[b'c'; 64][..], b"d"].concat();
        assert_eq!(buf.to_vec(), expected);
        assert_eq!(buf.dropped_bytes(), 0);
        assert!(!path.exists());
    }

    #[test]
    fn buffered_spill_writes_preserve_exact_bytes_across_buffer_boundaries() {
        let mut buf = SpillBuffer::with_limits(1024, u64::MAX);
        let mut expected = Vec::new();
        for i in 0..2000u32 {
            let line = format!("row-{i:04}-payload-0123456789abcdef\n");
            buf.write_bytes(line.as_bytes());
            expected.extend_from_slice(line.as_bytes());
        }
        // Leave an unflushed tail in the 64 KiB BufWriter before reading back.
        buf.write_bytes(b"unflushed-tail");
        expected.extend_from_slice(b"unflushed-tail");

        assert!(buf.is_spilled());
        assert_eq!(buf.in_memory_bytes(), 0);
        assert_eq!(buf.len(), expected.len() as u64);
        assert_eq!(buf.to_vec(), expected);
    }

    #[test]
    fn strip_leading_byte_flushes_buffered_tail_before_reading() {
        let mut buf = SpillBuffer::with_limits(16, 4096);
        // Spills immediately, but all bytes remain unflushed in the 64 KiB BufWriter.
        buf.write_bytes(b"Sbuffered-only-payload-0123456789");
        assert!(buf.is_spilled());
        let path = buf.spill_path().unwrap().to_path_buf();
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);

        assert!(buf.strip_leading_byte(b'S'));
        assert!(!buf.strip_leading_byte(b'S'));
        buf.write_bytes(b"-tail");
        assert_eq!(buf.to_vec(), b"buffered-only-payload-0123456789-tail");
    }

    #[test]
    fn spill_buffer_100k_small_lines_roundtrip() {
        let start = std::time::Instant::now();
        let mut buf = SpillBuffer::new();
        for i in 0..100_000u32 {
            writeln!(buf, "line-{i:06}: payload").unwrap();
        }
        let write_elapsed = start.elapsed();

        assert!(buf.is_spilled());
        assert_eq!(buf.in_memory_bytes(), 0);
        assert_eq!(buf.dropped_bytes(), 0);

        let reader = buf.reader().unwrap();
        let mut count = 0usize;
        let mut first = String::new();
        let mut last = String::new();
        for line in reader.lines() {
            let line = line.unwrap();
            if count == 0 {
                first = line;
            } else {
                last = line;
            }
            count += 1;
        }
        assert_eq!(count, 100_000);
        assert_eq!(first, "line-000000: payload");
        assert_eq!(last, "line-099999: payload");
        let _ = write_elapsed;
    }

    #[test]
    fn small_output_stays_strictly_in_memory_without_temp_file() {
        let mut buf = SpillBuffer::new();
        let data = vec![b'a'; DEFAULT_SPILL_RAM_THRESHOLD];
        buf.write_all(&data).unwrap();

        assert!(!buf.is_spilled());
        assert!(buf.spill_path().is_none());
        assert_eq!(buf.in_memory_bytes(), DEFAULT_SPILL_RAM_THRESHOLD);
        assert_eq!(buf.len(), DEFAULT_SPILL_RAM_THRESHOLD as u64);
        assert_eq!(buf.as_slice(), Some(data.as_slice()));
    }

    #[test]
    fn regression_guard_never_buffers_over_64kib_in_ram_for_1mib_output() {
        let mut buf = SpillBuffer::new();
        let chunk = [b'x'; 4096];
        for _ in 0..256 {
            buf.write_all(&chunk).unwrap();
            assert!(
                buf.in_memory_bytes() <= DEFAULT_SPILL_RAM_THRESHOLD,
                "SpillBuffer exceeded 64 KiB RAM threshold: {} bytes",
                buf.in_memory_bytes()
            );
        }

        assert!(buf.is_spilled());
        assert_eq!(buf.in_memory_bytes(), 0);
        assert_eq!(buf.len(), 1024 * 1024);
        assert_eq!(buf.dropped_bytes(), 0);

        // Verify full contents stream back intact
        let mut out = Vec::new();
        let copied = buf.copy_to(&mut out).unwrap();
        assert_eq!(copied, 1024 * 1024);
        assert!(out.iter().all(|&b| b == b'x'));
    }

    #[test]
    fn disk_cap_drops_overflow_while_continuing_to_drain_reader_to_eof() {
        let mut buf = SpillBuffer::with_limits(1024, 4096);
        let input = vec![b'z'; 10_000];
        let drained = buf.drain_reader(Cursor::new(&input)).unwrap();

        assert_eq!(drained, 10_000);
        assert!(buf.is_spilled());
        assert_eq!(buf.len(), 4096);
        assert_eq!(buf.dropped_bytes(), 10_000 - 4096);
        assert_eq!(buf.to_vec().len(), 4096);
    }

    #[test]
    fn temp_file_is_deleted_on_drop() {
        let path = {
            let mut buf = SpillBuffer::with_limits(64, 4096);
            buf.write_all(&[b'k'; 256]).unwrap();
            assert!(buf.is_spilled());
            let p = buf.spill_path().unwrap().to_path_buf();
            assert!(p.exists());
            p
        };
        assert!(!path.exists(), "spill temp file leaked: {}", path.display());
    }

    #[test]
    fn strip_leading_byte_works_in_memory_and_after_spilling() {
        // In memory
        let mut mem = SpillBuffer::with_limits(1024, 4096);
        mem.write_all(b"Shello").unwrap();
        assert!(mem.strip_leading_byte(b'S'));
        assert!(!mem.strip_leading_byte(b'S'));
        assert_eq!(mem.as_slice(), Some(b"hello".as_slice()));
        assert_eq!(mem.len(), 5);

        // Spilled to disk
        let mut spilled = SpillBuffer::with_limits(16, 4096);
        let mut payload = vec![b'S'];
        payload.extend_from_slice(&[b'b'; 128]);
        spilled.write_all(&payload).unwrap();
        assert!(spilled.is_spilled());
        assert!(spilled.strip_leading_byte(b'S'));
        assert_eq!(spilled.len(), 128);
        assert_eq!(spilled.to_vec(), vec![b'b'; 128]);

        // Writing after strip_leading_byte seeks back to EOF properly
        spilled.write_all(b"END").unwrap();
        assert_eq!(spilled.len(), 131);
        let mut expected = vec![b'b'; 128];
        expected.extend_from_slice(b"END");
        assert_eq!(spilled.to_vec(), expected);
    }

    #[test]
    fn bufread_streams_lines_from_spilled_buffer() {
        let mut buf = SpillBuffer::with_limits(32, 8192);
        for i in 1..=50 {
            writeln!(buf, "line {i}").unwrap();
        }
        assert!(buf.is_spilled());
        let reader = buf.reader().unwrap();
        let lines: Vec<String> = reader.lines().map(Result::unwrap).collect();
        assert_eq!(lines.len(), 50);
        assert_eq!(lines[0], "line 1");
        assert_eq!(lines[49], "line 50");
    }
}

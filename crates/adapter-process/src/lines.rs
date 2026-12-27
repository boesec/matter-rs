//! Reading the output of a program line by line, with a bound on what a line may take.

use tokio::io::{AsyncRead, AsyncReadExt};

/// How many bytes are read from the program at once.
const CHUNK_BYTES: usize = 4096;

/// What happens to a line that is longer than the bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TooLong {
    /// Reading ends with [`LineError::TooLong`].
    Fail,
    /// The start of the line, as long as the bound, is the line; the rest of it is dropped.
    /// Every piece of the rest that is read comes as an empty line, so that the reader never
    /// reads more than one piece without returning.
    Cut,
}

/// Why no further line can be read.
#[derive(Debug)]
pub(crate) enum LineError {
    /// A line is longer than the bound.
    TooLong,
    /// Reading failed.
    Io(std::io::Error),
}

/// Reads lines of at most `max` bytes. It never holds more than `max` bytes of a line plus
/// one chunk, however long the line is that the program writes.
pub(crate) struct LineReader<R> {
    reader: R,
    /// What was read and is no finished line yet.
    buffer: Vec<u8>,
    /// How much of `buffer` has been searched for a line end.
    searched: usize,
    chunk: Box<[u8; CHUNK_BYTES]>,
    max: usize,
    too_long: TooLong,
    /// The rest of a line that was cut is being dropped.
    dropping: bool,
    ended: bool,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub(crate) fn new(reader: R, max: usize, too_long: TooLong) -> Self {
        Self {
            reader,
            buffer: Vec::new(),
            searched: 0,
            chunk: Box::new([0; CHUNK_BYTES]),
            max,
            too_long,
            dropping: false,
            ended: false,
        }
    }

    /// The next line without its line end (`\n` or `\r\n`), or `None` at the end of the
    /// output; what follows the last line end is a line too.
    ///
    /// Dropping the future loses nothing: what was read stays in the reader.
    pub(crate) async fn next(&mut self) -> Result<Option<Vec<u8>>, LineError> {
        loop {
            if let Some(found) = self.buffer[self.searched..]
                .iter()
                .position(|byte| *byte == b'\n')
            {
                let end = self.searched + found;
                let mut line: Vec<u8> = self.buffer.drain(..=end).collect();
                self.searched = 0;
                if self.dropping {
                    // The end of a line whose start was handed out already.
                    self.dropping = false;
                    continue;
                }
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if line.len() > self.max {
                    match self.too_long {
                        TooLong::Fail => return Err(LineError::TooLong),
                        TooLong::Cut => line.truncate(self.max),
                    }
                }
                return Ok(Some(line));
            }
            self.searched = self.buffer.len();
            if self.dropping {
                // One piece of the rest was read and is dropped. The caller hears of it, so
                // that it is the caller who decides how fast a line without end is read.
                let dropped = !self.buffer.is_empty();
                self.buffer.clear();
                self.searched = 0;
                if dropped {
                    return Ok(Some(Vec::new()));
                }
            } else if self.buffer.len() > self.max {
                match self.too_long {
                    TooLong::Fail => return Err(LineError::TooLong),
                    TooLong::Cut => {
                        let mut line = std::mem::take(&mut self.buffer);
                        line.truncate(self.max);
                        self.searched = 0;
                        self.dropping = true;
                        return Ok(Some(line));
                    }
                }
            }
            if self.ended {
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                self.searched = 0;
                return Ok(Some(std::mem::take(&mut self.buffer)));
            }
            match self.reader.read(&mut self.chunk[..]).await {
                Ok(0) => self.ended = true,
                Ok(read) => self.buffer.extend_from_slice(&self.chunk[..read]),
                Err(error) => return Err(LineError::Io(error)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::{LineError, LineReader, TooLong};

    async fn lines(input: &[u8], max: usize, too_long: TooLong) -> (Vec<Vec<u8>>, bool) {
        let mut reader = LineReader::new(input, max, too_long);
        let mut lines = Vec::new();
        loop {
            match reader.next().await {
                Ok(Some(line)) => lines.push(line),
                Ok(None) => return (lines, false),
                Err(LineError::TooLong) => return (lines, true),
                Err(LineError::Io(error)) => panic!("{error}"),
            }
        }
    }

    #[tokio::test]
    async fn lines_come_without_their_ends() {
        let (found, failed) = lines(b"one\ntwo\r\n\nlast", 100, TooLong::Fail).await;
        assert!(!failed);
        assert_eq!(found, [&b"one"[..], b"two", b"", b"last"]);
        assert_eq!(lines(b"", 100, TooLong::Fail).await.0.len(), 0);
        assert_eq!(lines(b"\n", 100, TooLong::Fail).await.0, [b""]);
    }

    #[tokio::test]
    async fn a_line_of_exactly_the_bound_is_taken_and_a_longer_one_fails() {
        let (found, failed) = lines(b"12345\nabc\n", 5, TooLong::Fail).await;
        assert_eq!((found.len(), failed), (2, false));
        let (found, failed) = lines(b"ok\n123456\nabc\n", 5, TooLong::Fail).await;
        assert_eq!(found, [b"ok"]);
        assert!(failed);
        // Without a line end in sight the reader gives up as soon as the bound is passed.
        let endless = vec![b'x'; 100_000];
        let (found, failed) = lines(&endless, 5, TooLong::Fail).await;
        assert!(found.is_empty() && failed);
    }

    #[tokio::test]
    async fn a_long_line_is_cut_and_the_next_one_is_whole() {
        let mut input = vec![b'x'; 20_000];
        input.extend_from_slice(b"\nnext\n");
        input.extend_from_slice(&[b'y'; 9]);
        let (found, failed) = lines(&input, 8, TooLong::Cut).await;
        assert!(!failed);
        // The rest of the first line comes as empty lines, a few thousand bytes each.
        let pieces = found.iter().filter(|line| line.is_empty()).count();
        assert!((1..=20_000 / 8).contains(&pieces), "{pieces}");
        let found: Vec<&[u8]> = found
            .iter()
            .map(Vec::as_slice)
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(found, [&b"xxxxxxxx"[..], b"next", b"yyyyyyyy"]);
    }

    /// The reader holds a bounded amount however much the program writes without a line end.
    #[tokio::test]
    async fn an_endless_line_takes_bounded_memory() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let writing = tokio::spawn(async move {
            let block = [b'z'; 1024];
            for _ in 0..4096 {
                if writer.write_all(&block).await.is_err() {
                    return;
                }
            }
        });
        let mut reader = LineReader::new(reader, 64, TooLong::Cut);
        assert_eq!(reader.next().await.unwrap().unwrap().len(), 64);
        // Four megabytes later nothing has piled up.
        let mut pieces = 0;
        while let Some(piece) = reader.next().await.unwrap() {
            assert!(piece.is_empty());
            assert!(reader.buffer.capacity() <= 64 + 2 * super::CHUNK_BYTES);
            pieces += 1;
        }
        assert!(pieces >= 4096 * 1024 / super::CHUNK_BYTES - 1, "{pieces}");
        writing.await.unwrap();
    }

    /// A read that is given up half way keeps what it had.
    #[tokio::test]
    async fn a_dropped_read_loses_nothing() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let mut reader = LineReader::new(reader, 100, TooLong::Fail);
        writer.write_all(b"half").await.unwrap();
        let pending =
            tokio::time::timeout(std::time::Duration::from_millis(20), reader.next()).await;
        assert!(pending.is_err(), "there is no whole line yet");
        writer.write_all(b" and half\n").await.unwrap();
        assert_eq!(reader.next().await.unwrap().unwrap(), b"half and half");
    }
}

//! Lines of a bounded length from a stream.

use std::io;

use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};

/// What reading the next line gave.
pub(super) enum Line {
    /// A line, without its line feed.
    Text(Vec<u8>),
    /// A line that is longer than the limit; it was skipped to its end.
    TooLong,
    /// The other side closed the connection.
    End,
}

/// Reads lines of a bounded length.
pub(super) struct Lines<R> {
    reader: BufReader<R>,
    /// The longest line that is kept, in bytes, without its line feed.
    max: usize,
    /// The part of the line that has arrived.
    line: Vec<u8>,
    /// Whether the line that is arriving is too long already.
    too_long: bool,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    pub(super) fn new(reader: R, max: usize) -> Self {
        Self {
            reader: BufReader::new(reader),
            max,
            line: Vec::new(),
            too_long: false,
        }
    }

    /// The next line. A line that is too long is not kept: its bytes are dropped as they
    /// arrive, so the other side cannot make this one hold more than one line's worth.
    ///
    /// The future may be dropped at any time: the part of a line that has arrived is kept
    /// for the next call.
    pub(super) async fn next(&mut self) -> io::Result<Line> {
        loop {
            let buffer = self.reader.fill_buf().await?;
            if buffer.is_empty() {
                return Ok(Line::End);
            }
            let (taken, complete) = match buffer.iter().position(|byte| *byte == b'\n') {
                Some(end) => (end + 1, true),
                None => (buffer.len(), false),
            };
            if !self.too_long {
                let text = &buffer[..taken - usize::from(complete)];
                if self.line.len() + text.len() > self.max {
                    self.too_long = true;
                    self.line = Vec::new();
                } else {
                    self.line.extend_from_slice(text);
                }
            }
            self.reader.consume(taken);
            if complete {
                let line = std::mem::take(&mut self.line);
                return Ok(if std::mem::take(&mut self.too_long) {
                    Line::TooLong
                } else {
                    Line::Text(line)
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Line, Lines};

    async fn all(input: &[u8], max: usize) -> Vec<Option<Vec<u8>>> {
        let mut lines = Lines::new(input, max);
        let mut found = Vec::new();
        loop {
            match lines.next().await.expect("a slice does not fail") {
                Line::Text(line) => found.push(Some(line)),
                Line::TooLong => found.push(None),
                Line::End => return found,
            }
        }
    }

    #[tokio::test]
    async fn lines_are_split_and_long_ones_are_skipped() {
        assert_eq!(
            all(b"one\n\ntwo two\nthis one is too long\nok\nunfinished", 8).await,
            [
                Some(b"one".to_vec()),
                Some(Vec::new()),
                Some(b"two two".to_vec()),
                None,
                Some(b"ok".to_vec()),
            ]
        );
        assert_eq!(all(b"12345678\n123456789\n", 8).await.len(), 2);
        assert_eq!(all(b"", 8).await, []);
    }
}

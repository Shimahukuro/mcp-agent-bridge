use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};
use tokio::io::{AsyncBufRead, AsyncRead, BufReader, ReadBuf};

/// Bridge discards an oversized request without replying. Filter whole lines
/// before handing the stream to rmcp, which now replies to some oversized lines.
pub(super) struct BoundedLines<R> {
    input: BufReader<R>,
    limit: usize,
    line: Vec<u8>,
    draining: bool,
    sent: Option<usize>,
}

impl<R: AsyncRead> BoundedLines<R> {
    pub(super) fn new(input: R, limit: usize) -> Self {
        Self {
            input: BufReader::new(input),
            limit,
            line: Vec::new(),
            draining: false,
            sent: None,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for BoundedLines<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if output.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        // Bound the work in one poll even while discarding a continuous stream.
        for _ in 0..16 {
            if let Some(sent) = this.sent {
                let length = (this.line.len() - sent).min(output.remaining());
                let end = sent + length;
                output.put_slice(&this.line[sent..end]);
                if end == this.line.len() {
                    this.line.clear();
                    this.sent = None;
                } else {
                    this.sent = Some(end);
                }
                return Poll::Ready(Ok(()));
            }

            let mut input = Pin::new(&mut this.input);
            let chunk = ready!(input.as_mut().poll_fill_buf(cx))?;
            if chunk.is_empty() {
                this.line.clear();
                return Poll::Ready(Ok(()));
            }

            let newline = chunk.iter().position(|&byte| byte == b'\n');
            let length = newline.map_or(chunk.len(), |index| index + 1);
            if this.draining || length > this.limit - this.line.len() {
                this.line.clear();
                this.draining = newline.is_none();
            } else {
                this.line.extend_from_slice(&chunk[..length]);
                if newline.is_some() {
                    this.sent = Some(0);
                }
            }
            input.consume(length);
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::BoundedLines;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    #[tokio::test]
    async fn discards_oversized_and_partial_lines_and_preserves_the_next_frame() {
        let mut wire = b"1234567\n12345678\nhi\n".to_vec();
        wire.extend_from_slice(&[b'x'; 150_000]);
        wire.extend_from_slice(b"\r\nabc\r\npartial");
        let mut read = BoundedLines::new(wire.as_slice(), 8);
        let mut kept = Vec::new();
        read.read_to_end(&mut kept).await.unwrap();
        assert_eq!(kept, b"1234567\nhi\nabc\r\n");
    }

    #[tokio::test]
    async fn preserves_split_frames_and_resynchronizes_after_a_split_oversized_frame() {
        let (input, mut writer) = duplex(3);
        let mut read = BoundedLines::new(input, 8);
        let mut kept = Vec::new();
        let send = async {
            for chunk in [
                b"123".as_slice(),
                b"4567\n123",
                b"456789",
                b"\nnext\npa",
                b"rtial",
            ] {
                writer.write_all(chunk).await.unwrap();
            }
            writer.shutdown().await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let ((), result) = tokio::join!(send, read.read_to_end(&mut kept));
            result.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(kept, b"1234567\nnext\n");
    }
}

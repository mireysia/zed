//! Streams of a web IDE session, and the frames of its process streams.
//!
//! Every bidirectional WebTransport stream starts with a [`StreamType`] byte. The control stream
//! carries the `Envelope` protocol. A process stream carries one terminal: `serve` relays it,
//! minus the type byte and without reading it, to the process socket of the project server. On
//! the stream and on the socket alike, a frame is a `u32` little-endian length followed by a
//! `TerminalClientFrame` from the client or a `TerminalServerFrame` from the server.
//!
//! Frame lengths come from the network, so they are checked against a limit before the frame is
//! buffered.

use anyhow::{Context as _, Result};
use rpc::proto::Message;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamType {
    /// The `Envelope` protocol. The first stream of a session, and its only one of this type.
    Control = 0x01,
    /// One terminal.
    Process = 0x02,
    // 0x03 is reserved for file transfers.
}

impl StreamType {
    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0x01 => Some(Self::Control),
            0x02 => Some(Self::Process),
            _ => None,
        }
    }

    pub fn to_byte(self) -> u8 {
        self as u8
    }
}

pub const FRAME_LEN_SIZE: usize = size_of::<u32>();
/// Upper bound on a frame from the client.
pub const MAX_CLIENT_FRAME_LEN: usize = 1024 * 1024;
/// Upper bound on the data of a single `TerminalInput`.
pub const MAX_INPUT_LEN: usize = 64 * 1024;
/// Upper bound on a frame from the server, which a full snapshot can approach.
pub const MAX_SERVER_FRAME_LEN: usize = 32 * 1024 * 1024;
/// Upper bound on the data of a single `TerminalOutput`.
pub const MAX_OUTPUT_LEN: usize = 32 * 1024;

/// Appends the length-prefixed encoding of `message` to `buffer`.
pub fn encode_frame(message: &impl Message, buffer: &mut Vec<u8>) -> Result<()> {
    let len = message.encoded_len();
    let len_prefix = u32::try_from(len).context("frame too large")?;
    buffer.reserve(FRAME_LEN_SIZE + len);
    buffer.extend_from_slice(&len_prefix.to_le_bytes());
    message.encode(buffer)?;
    Ok(())
}

/// Splits received bytes into frames, whatever the boundaries of the reads.
pub struct FrameDecoder {
    buffer: Vec<u8>,
    start: usize,
    max_len: usize,
}

impl FrameDecoder {
    pub fn new(max_len: usize) -> Self {
        Self {
            buffer: Vec::new(),
            start: 0,
            max_len,
        }
    }

    /// Adds received bytes. Call [`Self::next_frame`] until it returns `None` before adding more,
    /// so that an oversized length is refused before its frame is buffered.
    pub fn push(&mut self, bytes: &[u8]) {
        if self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
        } else if self.start >= self.buffer.len() / 2 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        self.buffer.extend_from_slice(bytes);
    }

    /// The next complete frame, if any.
    pub fn next_frame<M: Message + Default>(&mut self) -> Result<Option<M>> {
        let pending = &self.buffer[self.start..];
        let Some(prefix) = pending.first_chunk::<FRAME_LEN_SIZE>() else {
            return Ok(None);
        };
        let len = u32::from_le_bytes(*prefix) as usize;
        anyhow::ensure!(
            len <= self.max_len,
            "frame of {len} bytes exceeds the {} bytes limit",
            self.max_len
        );
        let Some(body) = pending.get(FRAME_LEN_SIZE..FRAME_LEN_SIZE + len) else {
            return Ok(None);
        };
        let message = M::decode(body).context("decoding a frame")?;
        self.start += FRAME_LEN_SIZE + len;
        Ok(Some(message))
    }

    /// Checks, once the stream has ended, that it did not end inside a frame.
    pub fn finish(&self) -> Result<()> {
        anyhow::ensure!(
            self.start == self.buffer.len(),
            "the stream ended inside a frame"
        );
        Ok(())
    }
}

/// Reads one frame of at most `max_len` bytes. Returns `None` when the stream ends cleanly
/// between two frames.
pub async fn read_frame<M, R>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    max_len: usize,
) -> Result<Option<M>>
where
    M: Message + Default,
    R: AsyncRead + Unpin,
{
    let mut prefix = [0; FRAME_LEN_SIZE];
    let mut read = 0;
    while read < FRAME_LEN_SIZE {
        let count = reader.read(&mut prefix[read..]).await?;
        if count == 0 {
            anyhow::ensure!(read == 0, "the stream ended inside a frame length");
            return Ok(None);
        }
        read += count;
    }
    let len = u32::from_le_bytes(prefix) as usize;
    anyhow::ensure!(
        len <= max_len,
        "frame of {len} bytes exceeds the {max_len} bytes limit"
    );
    buffer.resize(len, 0);
    reader
        .read_exact(buffer)
        .await
        .context("the stream ended inside a frame")?;
    Ok(Some(
        M::decode(buffer.as_slice()).context("decoding a frame")?,
    ))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    buffer: &mut Vec<u8>,
    message: &impl Message,
) -> Result<()> {
    buffer.clear();
    encode_frame(message, buffer)?;
    writer.write_all(buffer).await?;
    Ok(())
}

pub async fn write_stream_type<W: AsyncWrite + Unpin>(
    writer: &mut W,
    stream_type: StreamType,
) -> Result<()> {
    writer.write_all(&[stream_type.to_byte()]).await?;
    Ok(())
}

/// Reads the type byte of a stream. Returns the byte itself when it is not a known type.
pub async fn read_stream_type<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Result<StreamType, u8>> {
    let byte = reader
        .read_u8()
        .await
        .context("the stream ended before its type")?;
    Ok(StreamType::from_byte(byte).ok_or(byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpc::proto::{self, terminal_client_frame, terminal_server_frame};

    fn input(data: &[u8]) -> proto::TerminalClientFrame {
        proto::TerminalClientFrame {
            frame: Some(terminal_client_frame::Frame::Input(proto::TerminalInput {
                data: data.to_vec(),
                input_seq: 7,
            })),
        }
    }

    fn output(offset: u64, data: &[u8]) -> proto::TerminalServerFrame {
        proto::TerminalServerFrame {
            frame: Some(terminal_server_frame::Frame::Output(
                proto::TerminalOutput {
                    offset,
                    data: data.to_vec(),
                    input_ack: 0,
                },
            )),
        }
    }

    #[test]
    fn stream_types_are_parsed() {
        assert_eq!(StreamType::from_byte(0x01), Some(StreamType::Control));
        assert_eq!(StreamType::from_byte(0x02), Some(StreamType::Process));
        for unknown in [0x00, 0x03, 0xff] {
            assert_eq!(StreamType::from_byte(unknown), None);
        }
        for stream_type in [StreamType::Control, StreamType::Process] {
            assert_eq!(
                StreamType::from_byte(stream_type.to_byte()),
                Some(stream_type)
            );
        }
    }

    #[test]
    fn frames_are_decoded_whatever_the_read_boundaries() {
        let frames = [input(b"ls\r"), input(&[]), input(&[0x1b; 300])];
        let mut bytes = Vec::new();
        for frame in &frames {
            encode_frame(frame, &mut bytes).expect("encoding");
        }
        for chunk_len in [1, 2, 3, 5, 64, bytes.len()] {
            let mut decoder = FrameDecoder::new(MAX_CLIENT_FRAME_LEN);
            let mut decoded = Vec::new();
            for chunk in bytes.chunks(chunk_len) {
                decoder.push(chunk);
                while let Some(frame) = decoder
                    .next_frame::<proto::TerminalClientFrame>()
                    .expect("valid frames")
                {
                    decoded.push(frame);
                }
            }
            decoder.finish().expect("no partial frame");
            assert_eq!(decoded, frames, "chunks of {chunk_len} bytes");
        }
    }

    #[test]
    fn oversized_frames_are_refused_from_their_length() {
        let mut decoder = FrameDecoder::new(MAX_CLIENT_FRAME_LEN);
        decoder.push(&(MAX_CLIENT_FRAME_LEN as u32 + 1).to_le_bytes());
        assert!(decoder.next_frame::<proto::TerminalClientFrame>().is_err());

        let mut stream = (MAX_SERVER_FRAME_LEN as u32 + 1).to_le_bytes().to_vec();
        stream.extend_from_slice(&[0; 16]);
        let mut buffer = Vec::new();
        let result = smol::block_on(read_frame::<proto::TerminalServerFrame, _>(
            &mut stream.as_slice(),
            &mut buffer,
            MAX_SERVER_FRAME_LEN,
        ));
        assert!(result.is_err());
        assert!(
            buffer.is_empty(),
            "nothing is allocated for a refused frame"
        );
    }

    #[test]
    fn truncated_frames_are_errors() {
        let mut bytes = Vec::new();
        encode_frame(&output(0, b"hello"), &mut bytes).expect("encoding");

        let mut buffer = Vec::new();
        for truncated_len in [2, FRAME_LEN_SIZE + 3] {
            let result = smol::block_on(read_frame::<proto::TerminalServerFrame, _>(
                &mut &bytes[..truncated_len],
                &mut buffer,
                MAX_SERVER_FRAME_LEN,
            ));
            assert!(result.is_err(), "truncated to {truncated_len} bytes");

            let mut decoder = FrameDecoder::new(MAX_SERVER_FRAME_LEN);
            decoder.push(&bytes[..truncated_len]);
            assert!(matches!(
                decoder.next_frame::<proto::TerminalServerFrame>(),
                Ok(None)
            ));
            assert!(decoder.finish().is_err());
        }

        let result = smol::block_on(read_frame::<proto::TerminalServerFrame, _>(
            &mut &bytes[..0],
            &mut buffer,
            MAX_SERVER_FRAME_LEN,
        ));
        assert!(matches!(result, Ok(None)), "a clean end between frames");

        let result = smol::block_on(read_frame::<proto::TerminalServerFrame, _>(
            &mut bytes.as_slice(),
            &mut buffer,
            MAX_SERVER_FRAME_LEN,
        ));
        assert_eq!(result.expect("a complete frame"), Some(output(0, b"hello")));
    }

    #[test]
    fn garbage_frames_are_errors() {
        let mut decoder = FrameDecoder::new(MAX_CLIENT_FRAME_LEN);
        decoder.push(&3u32.to_le_bytes());
        decoder.push(&[0xff, 0xff, 0xff]);
        assert!(decoder.next_frame::<proto::TerminalClientFrame>().is_err());
    }

    #[test]
    fn stream_types_are_read() {
        let result = smol::block_on(read_stream_type(&mut &[0x02, 0x00][..]));
        assert_eq!(result.expect("a type byte"), Ok(StreamType::Process));
        let result = smol::block_on(read_stream_type(&mut &[0x7f][..]));
        assert_eq!(result.expect("a type byte"), Err(0x7f));
        assert!(smol::block_on(read_stream_type(&mut &[][..])).is_err());
    }
}

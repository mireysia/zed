//! Framing of the streams of a web IDE session, without any I/O.
//!
//! Every bidirectional WebTransport stream starts with a [`StreamType`] byte. After it, every
//! stream carries frames: a `u32` little-endian length followed by a protobuf message. The
//! control stream carries `Envelope`s, the regular remote protocol. A process stream carries one
//! terminal, with `TerminalClientFrame`s from the client and `TerminalServerFrame`s from the
//! server.
//!
//! The decoders take bytes as they arrive and hand out whole messages, so the same framing
//! serves Tokio streams on desktop and the browser's streams in the web client. Lengths come from
//! the network: they are checked against a limit before the message is buffered.

use anyhow::{Context as _, Result};
use proto::{Envelope, Message};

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

    /// The priority of the stream's sending side, on the server and on the client alike: QUIC
    /// and browsers send the streams of higher priority first. The control stream goes before
    /// terminals: with its flow control, a flooded terminal has enough data in flight to fill
    /// the link, and would starve the RPC otherwise. Keystroke echoes are small and get through
    /// anyway. File transfers will come last.
    pub fn send_priority(self) -> i32 {
        match self {
            Self::Control => 2,
            Self::Process => 1,
        }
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
/// Upper bound on a single `Envelope` of the control stream, in either direction.
pub const MAX_ENVELOPE_LEN: usize = 64 * 1024 * 1024;

/// Appends the length-prefixed encoding of `message` to `buffer`.
pub fn encode_frame(message: &impl Message, buffer: &mut Vec<u8>) -> Result<()> {
    let len = message.encoded_len();
    let len_prefix = u32::try_from(len).context("frame too large")?;
    buffer.reserve(FRAME_LEN_SIZE + len);
    buffer.extend_from_slice(&len_prefix.to_le_bytes());
    message.encode(buffer)?;
    Ok(())
}

/// Appends the length-prefixed encoding of `envelope` to `buffer`, as the control stream
/// carries it.
pub fn encode_envelope(envelope: &Envelope, buffer: &mut Vec<u8>) -> Result<()> {
    encode_frame(envelope, buffer)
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

/// Splits the bytes of a control stream into `Envelope`s, refusing lengths above
/// [`MAX_ENVELOPE_LEN`].
pub struct EnvelopeDecoder(FrameDecoder);

impl Default for EnvelopeDecoder {
    fn default() -> Self {
        Self(FrameDecoder::new(MAX_ENVELOPE_LEN))
    }
}

impl EnvelopeDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds received bytes. Call [`Self::next_envelope`] until it returns `None` before adding
    /// more, so that an oversized length is refused before its message is buffered.
    pub fn push(&mut self, bytes: &[u8]) {
        self.0.push(bytes);
    }

    /// The next complete `Envelope`, if any.
    pub fn next_envelope(&mut self) -> Result<Option<Envelope>> {
        self.0.next_frame()
    }

    /// Checks, once the stream has ended, that it did not end inside a message.
    pub fn finish(&self) -> Result<()> {
        self.0.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{EnvelopedMessage as _, terminal_client_frame, terminal_server_frame};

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

    /// Cuts `bytes` before each offset of `cuts`.
    fn split_at<'a>(bytes: &'a [u8], cuts: &[usize]) -> Vec<&'a [u8]> {
        let mut chunks = Vec::new();
        let mut start = 0;
        for &cut in cuts {
            chunks.push(&bytes[start..cut]);
            start = cut;
        }
        chunks.push(&bytes[start..]);
        chunks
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
    fn the_control_stream_goes_first() {
        assert!(StreamType::Control.send_priority() > StreamType::Process.send_priority());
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
    fn envelopes_are_decoded_wherever_the_stream_is_cut() {
        let envelopes = [
            proto::RemoteStarted {}.into_envelope(0, None, None),
            proto::Ping {}.into_envelope(1, None, None),
            proto::AddWorktree {
                path: "/workspace/repo".to_string(),
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                visible: true,
            }
            .into_envelope(2, Some(1), None),
        ];
        let mut bytes = Vec::new();
        for envelope in &envelopes {
            encode_envelope(envelope, &mut bytes).expect("encoding");
        }
        // Every way to cut the stream in two or three pieces: inside a length, between a length
        // and its message, inside a message, and between two messages.
        for first in 0..=bytes.len() {
            for second in [first, (first + 3).min(bytes.len()), bytes.len()] {
                let mut decoder = EnvelopeDecoder::new();
                let mut decoded = Vec::new();
                for chunk in split_at(&bytes, &[first, second]) {
                    decoder.push(chunk);
                    while let Some(envelope) = decoder.next_envelope().expect("valid envelopes") {
                        decoded.push(envelope);
                    }
                }
                decoder.finish().expect("no partial envelope");
                assert_eq!(decoded, envelopes, "cut at {first} and {second}");
            }
        }
    }

    #[test]
    fn oversized_lengths_are_refused_before_buffering() {
        let mut decoder = FrameDecoder::new(MAX_CLIENT_FRAME_LEN);
        decoder.push(&(MAX_CLIENT_FRAME_LEN as u32 + 1).to_le_bytes());
        assert!(decoder.next_frame::<proto::TerminalClientFrame>().is_err());
        assert!(
            decoder.buffer.capacity() < MAX_CLIENT_FRAME_LEN,
            "nothing is allocated for a refused frame"
        );

        let mut decoder = EnvelopeDecoder::new();
        decoder.push(&(MAX_ENVELOPE_LEN as u32 + 1).to_le_bytes());
        decoder.push(&[0; 16]);
        assert!(decoder.next_envelope().is_err());
        assert!(decoder.0.buffer.capacity() < MAX_ENVELOPE_LEN);

        // The limit itself is allowed: the decoder waits for the rest of the message.
        let mut decoder = EnvelopeDecoder::new();
        decoder.push(&(MAX_ENVELOPE_LEN as u32).to_le_bytes());
        assert!(matches!(decoder.next_envelope(), Ok(None)));
    }

    #[test]
    fn truncated_frames_are_errors() {
        let mut bytes = Vec::new();
        encode_frame(&output(0, b"hello"), &mut bytes).expect("encoding");
        for truncated_len in [2, FRAME_LEN_SIZE + 3] {
            let mut decoder = FrameDecoder::new(MAX_SERVER_FRAME_LEN);
            decoder.push(&bytes[..truncated_len]);
            assert!(matches!(
                decoder.next_frame::<proto::TerminalServerFrame>(),
                Ok(None)
            ));
            assert!(decoder.finish().is_err());
        }

        let mut decoder = FrameDecoder::new(MAX_SERVER_FRAME_LEN);
        decoder.finish().expect("a clean end before any frame");
        decoder.push(&bytes);
        assert_eq!(
            decoder
                .next_frame::<proto::TerminalServerFrame>()
                .expect("a complete frame"),
            Some(output(0, b"hello"))
        );
        decoder.finish().expect("a clean end between frames");
    }

    #[test]
    fn garbage_frames_are_errors() {
        let mut decoder = FrameDecoder::new(MAX_CLIENT_FRAME_LEN);
        decoder.push(&3u32.to_le_bytes());
        decoder.push(&[0xff, 0xff, 0xff]);
        assert!(decoder.next_frame::<proto::TerminalClientFrame>().is_err());

        let mut decoder = EnvelopeDecoder::new();
        decoder.push(&3u32.to_le_bytes());
        decoder.push(&[0xff, 0xff, 0xff]);
        assert!(decoder.next_envelope().is_err());
    }

    #[test]
    fn encoded_envelopes_have_a_little_endian_length() {
        let envelope = proto::Ping {}.into_envelope(42, None, None);
        let mut bytes = Vec::new();
        encode_envelope(&envelope, &mut bytes).expect("encoding");
        let len = u32::from_le_bytes(*bytes.first_chunk().expect("a length prefix")) as usize;
        assert_eq!(len, envelope.encoded_len());
        assert_eq!(bytes.len(), FRAME_LEN_SIZE + len);
    }
}

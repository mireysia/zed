//! Streams of a web IDE session, and the frames of its process streams.
//!
//! Every bidirectional WebTransport stream starts with a [`StreamType`] byte. The control stream
//! carries the `Envelope` protocol. A process stream carries one terminal: `serve` relays it,
//! minus the type byte and without reading it, to the process socket of the project server. On
//! the stream and on the socket alike, a frame is a `u32` little-endian length followed by a
//! `TerminalClientFrame` from the client or a `TerminalServerFrame` from the server.
//!
//! The framing itself is in `remote_codec`, which does no I/O. This module adds its Tokio
//! adapters, which the web client does without: it frames the browser's streams directly.

#[cfg(not(target_family = "wasm"))]
use std::pin::pin;

#[cfg(not(target_family = "wasm"))]
use anyhow::Context as _;
use anyhow::Result;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
#[cfg(not(target_family = "wasm"))]
use futures::{
    StreamExt as _,
    channel::mpsc::unbounded,
    future::{Either, select},
};
use rpc::proto;
#[cfg(not(target_family = "wasm"))]
use rpc::proto::Message;
#[cfg(not(target_family = "wasm"))]
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

pub use remote_codec::{
    FRAME_LEN_SIZE, FrameDecoder, MAX_CLIENT_FRAME_LEN, MAX_INPUT_LEN, MAX_OUTPUT_LEN,
    MAX_SERVER_FRAME_LEN, StreamType, encode_frame,
};

#[cfg(not(target_family = "wasm"))]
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

#[cfg(not(target_family = "wasm"))]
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

#[cfg(not(target_family = "wasm"))]
pub async fn write_stream_type<W: AsyncWrite + Unpin>(
    writer: &mut W,
    stream_type: StreamType,
) -> Result<()> {
    writer.write_all(&[stream_type.to_byte()]).await?;
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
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

/// The client side of a process stream, as channels of frames.
pub struct ProcessStream {
    /// The frames of the server. Ends when the server ends the stream, after an error if the
    /// stream broke.
    pub incoming: UnboundedReceiver<Result<proto::TerminalServerFrame>>,
    /// Dropping it finishes the stream, once the frames sent before it are written.
    pub outgoing: UnboundedSender<proto::TerminalClientFrame>,
}

#[cfg(not(target_family = "wasm"))]
/// Exchanges the frames of a process stream over `reader` and `writer`, whose type byte is
/// already written. Returns the stream, and the future that does its I/O, to run on Tokio.
///
/// The future is not tied to the stream's owner: when the owner drops the stream, it still
/// writes the frames sent before, such as the hangup of a closed terminal, and then finishes.
pub fn connect<R, W>(
    reader: R,
    writer: W,
) -> (ProcessStream, impl Future<Output = ()> + Send + 'static)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (incoming_tx, incoming_rx) = unbounded();
    let (outgoing_tx, outgoing_rx) = unbounded();
    let io = async move {
        let reading = pin!(read_server_frames(reader, incoming_tx));
        let writing = pin!(write_client_frames(writer, outgoing_rx));
        match select(reading, writing).await {
            // The server is done with the stream, so the frames still to send have no effect.
            Either::Left(((), _)) => {}
            Either::Right((result, _)) => {
                if let Err(error) = result {
                    log::debug!("writing to a process stream: {error:#}");
                }
            }
        }
    };
    (
        ProcessStream {
            incoming: incoming_rx,
            outgoing: outgoing_tx,
        },
        io,
    )
}

#[cfg(not(target_family = "wasm"))]
/// Reads frames until the server ends the stream. Frames that nobody listens to any more are
/// dropped without stopping: stopping here would also stop the writer, before it writes the
/// last frames of the owner.
async fn read_server_frames<R: AsyncRead + Unpin>(
    mut reader: R,
    incoming_tx: UnboundedSender<Result<proto::TerminalServerFrame>>,
) {
    let mut decoder = FrameDecoder::new(MAX_SERVER_FRAME_LEN);
    let mut buffer = vec![0; 64 * 1024];
    let result = async {
        loop {
            let count = reader
                .read(&mut buffer)
                .await
                .context("reading a process stream")?;
            if count == 0 {
                return decoder.finish();
            }
            decoder.push(&buffer[..count]);
            while let Some(frame) = decoder.next_frame::<proto::TerminalServerFrame>()? {
                incoming_tx.unbounded_send(Ok(frame)).ok();
            }
        }
    }
    .await;
    if let Err(error) = result {
        incoming_tx.unbounded_send(Err(error)).ok();
    }
}

#[cfg(not(target_family = "wasm"))]
async fn write_client_frames<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut outgoing_rx: UnboundedReceiver<proto::TerminalClientFrame>,
) -> Result<()> {
    let mut buffer = Vec::new();
    while let Some(frame) = outgoing_rx.next().await {
        write_frame(&mut writer, &mut buffer, &frame).await?;
    }
    writer.shutdown().await?;
    Ok(())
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
    fn oversized_frames_are_refused_from_their_length() {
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

    fn hangup() -> proto::TerminalClientFrame {
        proto::TerminalClientFrame {
            frame: Some(terminal_client_frame::Frame::Signal(
                proto::TerminalSignal {
                    signal: proto::terminal_signal::Signal::Hangup.into(),
                    target: proto::terminal_signal::Target::Shell.into(),
                },
            )),
        }
    }

    async fn read_client_frame(
        server: &mut tokio::io::DuplexStream,
    ) -> Option<proto::TerminalClientFrame> {
        let mut buffer = Vec::new();
        read_frame(server, &mut buffer, MAX_CLIENT_FRAME_LEN)
            .await
            .expect("a valid client frame")
    }

    #[test]
    fn connected_streams_exchange_frames() {
        let (client, mut server) = tokio::io::duplex(1024);
        let (client_reader, client_writer) = tokio::io::split(client);
        let (mut stream, io) = connect(client_reader, client_writer);
        let exchange = async move {
            stream
                .outgoing
                .unbounded_send(input(b"ls\r"))
                .expect("the stream is open");
            assert_eq!(read_client_frame(&mut server).await, Some(input(b"ls\r")));

            let mut bytes = Vec::new();
            encode_frame(&output(0, b"hello"), &mut bytes).expect("encoding");
            encode_frame(&output(5, b" world"), &mut bytes).expect("encoding");
            for chunk in bytes.chunks(3) {
                server.write_all(chunk).await.expect("writing");
            }
            for expected in [output(0, b"hello"), output(5, b" world")] {
                let frame = stream.incoming.next().await.expect("a frame");
                assert_eq!(frame.expect("a valid frame"), expected);
            }

            // The owner goes away right after hanging up: the hangup still reaches the server,
            // and the output that crosses it is dropped.
            stream
                .outgoing
                .unbounded_send(hangup())
                .expect("the stream is open");
            drop(stream);
            bytes.clear();
            encode_frame(&output(11, b"bye"), &mut bytes).expect("encoding");
            server.write_all(&bytes).await.expect("writing");
            assert_eq!(read_client_frame(&mut server).await, Some(hangup()));
            assert_eq!(
                read_client_frame(&mut server).await,
                None,
                "the client finished the stream"
            );
        };
        smol::block_on(futures::future::join(io, exchange));
    }

    #[test]
    fn broken_streams_end_with_an_error() {
        let (client, mut server) = tokio::io::duplex(1024);
        let (client_reader, client_writer) = tokio::io::split(client);
        let (mut stream, io) = connect(client_reader, client_writer);
        let exchange = async move {
            server
                .write_all(&3u32.to_le_bytes())
                .await
                .expect("writing");
            server.write_all(&[0xff; 3]).await.expect("writing");
            assert!(matches!(stream.incoming.next().await, Some(Err(_))));
            assert!(stream.incoming.next().await.is_none());

            let (client, server) = tokio::io::duplex(1024);
            let (client_reader, client_writer) = tokio::io::split(client);
            let (mut stream, io) = connect(client_reader, client_writer);
            let mut bytes = Vec::new();
            encode_frame(&output(0, b"cut"), &mut bytes).expect("encoding");
            let mut server = server;
            server.write_all(&bytes[..6]).await.expect("writing");
            drop(server);
            let (_, item) = futures::future::join(io, stream.incoming.next()).await;
            assert!(
                matches!(item, Some(Err(_))),
                "a stream that ends inside a frame is broken"
            );
        };
        smol::block_on(futures::future::join(io, exchange));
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

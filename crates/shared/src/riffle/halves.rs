//! The two directions of one control connection, on either carrier.
//!
//! The halves are separate owned values rather than one shared stream: a read
//! can then be armed (and pinned) while a write is in flight, on both ends.
//! `P` is the local transport, which differs between client and server on
//! Windows and is a `UnixStream` everywhere else.

use std::io;
use std::rc::Rc;

use compio::buf::BufResult;
use compio::buf::IoBuf;
use compio::buf::IoBufMut;
use compio::io::AsyncRead;
use compio::io::AsyncWrite;

use crate::riffle::quic;

/// The read half of a connection.
pub enum ReadHalf<P> {
    /// A pipe or domain socket. The two halves share one `Rc`.
    Pipe(Rc<P>),
    /// One direction of a QUIC bidirectional stream.
    Quic(quic::Reader),
}

impl<P> AsyncRead for ReadHalf<P>
where
    for<'a> &'a P: AsyncRead,
{
    async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
        match self {
            Self::Pipe(stream) => {
                let mut stream: &P = stream;
                stream.read(buf).await
            }
            Self::Quic(stream) => stream.read(buf).await,
        }
    }
}

/// The write half of a connection.
pub enum WriteHalf<P> {
    /// See [`ReadHalf::Pipe`].
    Pipe(Rc<P>),
    /// The other direction of the same QUIC stream.
    Quic(quic::Writer),
}

impl<P> AsyncWrite for WriteHalf<P>
where
    for<'a> &'a P: AsyncWrite,
{
    async fn write<B: IoBuf>(&mut self, buf: B) -> BufResult<usize, B> {
        match self {
            Self::Pipe(stream) => {
                let mut stream: &P = stream;
                stream.write(buf).await
            }
            Self::Quic(stream) => stream.write(buf).await,
        }
    }

    async fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Pipe(stream) => {
                let mut stream: &P = stream;
                stream.flush().await
            }
            Self::Quic(stream) => stream.flush().await,
        }
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        match self {
            Self::Pipe(stream) => {
                let mut stream: &P = stream;
                stream.shutdown().await
            }
            Self::Quic(stream) => stream.shutdown().await,
        }
    }
}

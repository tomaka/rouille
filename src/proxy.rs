// Copyright (c) 2016 The Rouille developers
// Licensed under the Apache License, Version 2.0
// <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT
// license <LICENSE-MIT or http://opensource.org/licenses/MIT>,
// at your option. All files in the project carrying such
// notice may not be copied, modified, or distributed except
// according to those terms.

//! Dispatch a request to another HTTP server.
//!
//! This module provides functionalities to dispatch a request to another server. This can be
//! used to make rouille behave as a reverse proxy.
//!
//! This function call will return immediately after the remote server has finished sending its
//! headers. The socket to the remote will be stored in the `ResponseBody` of the response.
//!
//! # Proxy() vs full_proxy()
//!
//! The difference between `proxy()` and `full_proxy()` is that if the target server fails to
//! return a proper error, the `proxy()` function will return an error (in the form of a
//! `ProxyError`) while the `full_proxy()` will return a `Response` with a status code indicating
//! an error.
//!
//! The `full_proxy()` function will only return an error if the body was already extracted from
//! the request before it was called. Since this indicates a logic error in the code, it is a good
//! idea to `unwrap()` the `Result` returned by `full_proxy()`.
//!
//! # Example
//!
//! You can for example dispatch to a different server depending on the host requested by the
//! client.
//!
//! ```
//! use rouille::{Request, Response};
//! use rouille::proxy;
//!
//! fn handle_request(request: &Request) -> Response {
//!     let config = match request.header("Host") {
//!         Some(h) if h == "domain1.com" => {
//!             proxy::ProxyConfig {
//!                 addr: "domain1.handler.localnetwork",
//!                 replace_host: None,
//!             }
//!         },
//!
//!         Some(h) if h == "domain2.com" => {
//!             proxy::ProxyConfig {
//!                 addr: "domain2.handler.localnetwork",
//!                 replace_host: None,
//!             }
//!         },
//!
//!         _ => return Response::empty_404()
//!     };
//!
//!     proxy::full_proxy(request, config).unwrap()
//! }
//! ```

use std::borrow::Cow;
use std::error;
use std::fmt;
use std::io;
use std::io::BufRead;
use std::io::Error as IoError;
use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::net::ToSocketAddrs;
use std::time::Duration;

use Request;
use Response;
use ResponseBody;

/// Error that can happen when dispatching the request to another server.
#[derive(Debug)]
pub enum ProxyError {
    /// Can't pass through the body of the request because it was already extracted.
    BodyAlreadyExtracted,

    /// Could not read the body from the request, or could not connect to the remote server, or
    /// the connection to the remote server closed unexpectedly.
    IoError(IoError),

    /// The destination server didn't produce compliant HTTP.
    HttpParseError,
}

impl From<IoError> for ProxyError {
    fn from(err: IoError) -> ProxyError {
        ProxyError::IoError(err)
    }
}

impl error::Error for ProxyError {
    #[inline]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match *self {
            ProxyError::IoError(ref e) => Some(e),
            _ => None,
        }
    }
}

impl fmt::Display for ProxyError {
    #[inline]
    fn fmt(&self, fmt: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        let description = match *self {
            ProxyError::BodyAlreadyExtracted => "the body of the request was already extracted",
            ProxyError::IoError(_) => {
                "could not read the body from the request, or could not connect to the remote \
                 server, or the connection to the remote server closed unexpectedly"
            }
            ProxyError::HttpParseError => "the destination server didn't produce compliant HTTP",
        };

        write!(fmt, "{}", description)
    }
}

/// Configuration for the reverse proxy.
#[derive(Debug, Clone)]
pub struct ProxyConfig<A> {
    /// The address to connect to. For example `example.com:80`.
    pub addr: A,
    /// If `Some`, the `Host` header will be replaced with this value.
    pub replace_host: Option<Cow<'static, str>>,
}

/// Sends the request to another HTTP server using the configuration.
///
/// If the function fails to get a response from the target, an error is returned. If you want
/// to instead return a response with a status code such as 502 (`Bad Gateway`) or 504
/// (`Gateway Time-out`), see `full_proxy`.
///
/// > **Note**: Implementation is very hacky for the moment.
///
/// > **Note**: SSL is not supported.
// TODO: ^
pub fn proxy<A>(request: &Request, config: ProxyConfig<A>) -> Result<Response, ProxyError>
where
    A: ToSocketAddrs,
{
    let mut socket = TcpStream::connect(config.addr)?;
    socket.set_read_timeout(Some(Duration::from_secs(60)))?;
    socket.set_write_timeout(Some(Duration::from_secs(60)))?;

    let mut data = match request.data() {
        Some(d) => d,
        None => return Err(ProxyError::BodyAlreadyExtracted),
    };

    socket
        .write_all(format!("{} {} HTTP/1.1\r\n", request.method(), request.raw_url()).as_bytes())?;
    for (header, value) in request.headers() {
        let value = if header == "Host" {
            if let Some(ref replace) = config.replace_host {
                &**replace
            } else {
                value
            }
        } else {
            value
        };
        if header == "Connection" {
            continue;
        }
        // These headers describe how the client framed the body. tiny-http has already decoded
        // it, so forwarding them as is would let the client choose where the destination server
        // thinks that the body ends. `BodyFraming` writes them again below.
        if header.eq_ignore_ascii_case("Transfer-Encoding")
            || header.eq_ignore_ascii_case("Content-Length")
        {
            continue;
        }

        socket.write_all(format!("{}: {}\r\n", header, value).as_bytes())?;
    }
    let framing = BodyFraming::from_request(request);
    framing.write_header(&mut socket)?;
    socket.write_all(b"Connection: close\r\n\r\n")?;
    framing.write_body(&mut data, &mut socket)?;

    let mut socket = io::BufReader::new(socket);

    let mut headers = Vec::new();
    let status_code;
    {
        let mut lines = socket.by_ref().lines();

        {
            let line = match lines.next() {
                Some(l) => l,
                None => return Err(ProxyError::HttpParseError),
            }?;
            let mut splits = line.splitn(3, ' ');
            let _ = splits.next();
            let status_str = match splits.next() {
                Some(l) => l,
                None => return Err(ProxyError::HttpParseError),
            };
            status_code = match status_str.parse() {
                Ok(s) => s,
                Err(_) => return Err(ProxyError::HttpParseError),
            };
        }

        for header in lines {
            let header = header?;
            if header.is_empty() {
                break;
            }

            let mut splits = header.splitn(2, ':');
            let header = match splits.next() {
                Some(v) => v,
                None => return Err(ProxyError::HttpParseError),
            };
            let val = match splits.next() {
                Some(v) => v,
                None => return Err(ProxyError::HttpParseError),
            };
            let val = &val[1..];

            headers.push((header.to_owned().into(), val.to_owned().into()));
        }
    }

    Ok(Response {
        status_code,
        headers,
        data: ResponseBody::from_reader(socket),
        upgrade: None,
    })
}

/// How the body of a request is delimited when it is sent to the destination server.
#[derive(Debug, PartialEq, Eq)]
enum BodyFraming {
    /// The request has no body.
    Empty,
    /// The body is exactly this number of bytes.
    Length(u64),
    /// The length isn't known in advance, so the body is sent with the chunked coding. Contains
    /// the value of the `Transfer-Encoding` header, whose last coding is always `chunked`.
    Chunked(String),
}

impl BodyFraming {
    fn from_request(request: &Request) -> BodyFraming {
        let has_header = |name| request.header(name).is_some();

        if !has_header("Transfer-Encoding") {
            match request.header("Content-Length").map(|v| v.parse()) {
                None => return BodyFraming::Empty,
                Some(Ok(length)) => return BodyFraming::Length(length),
                Some(Err(_)) => (),
            }
        }

        // tiny-http only removes the chunked coding, any other coding is still applied.
        let mut codings: Vec<&str> = request
            .headers()
            .filter(|(name, _)| name.eq_ignore_ascii_case("Transfer-Encoding"))
            .flat_map(|(_, value)| value.split(','))
            .map(|coding| coding.trim())
            .filter(|coding| !coding.is_empty() && !coding.eq_ignore_ascii_case("chunked"))
            .collect();
        codings.push("chunked");
        BodyFraming::Chunked(codings.join(", "))
    }

    fn write_header<W: Write>(&self, out: &mut W) -> io::Result<()> {
        match *self {
            BodyFraming::Empty => Ok(()),
            BodyFraming::Length(length) => write!(out, "Content-Length: {}\r\n", length),
            BodyFraming::Chunked(ref codings) => {
                write!(out, "Transfer-Encoding: {}\r\n", codings)
            }
        }
    }

    fn write_body<R: Read, W: Write>(&self, body: &mut R, out: &mut W) -> io::Result<()> {
        match *self {
            BodyFraming::Empty => Ok(()),
            // Never send more than what was announced.
            BodyFraming::Length(length) => io::copy(&mut body.take(length), out).map(|_| ()),
            BodyFraming::Chunked(_) => {
                let mut buffer = [0; 8 * 1024];
                loop {
                    let len = match body.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(len) => len,
                        Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        // The last chunk isn't sent, so that the destination server knows that
                        // the body is incomplete.
                        Err(e) => return Err(e),
                    };
                    write!(out, "{:x}\r\n", len)?;
                    out.write_all(&buffer[..len])?;
                    out.write_all(b"\r\n")?;
                }
                out.write_all(b"0\r\n\r\n")
            }
        }
    }
}

/// Error that can happen when calling `full_proxy`.
#[derive(Debug)]
pub enum FullProxyError {
    /// Can't pass through the body of the request because it was already extracted.
    BodyAlreadyExtracted,
}

impl error::Error for FullProxyError {}

impl fmt::Display for FullProxyError {
    #[inline]
    fn fmt(&self, fmt: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        let description = match *self {
            FullProxyError::BodyAlreadyExtracted => "the body of the request was already extracted",
        };

        write!(fmt, "{}", description)
    }
}

/// Sends the request to another HTTP server using the configuration.
///
/// Contrary to `proxy`, if the server fails to return a proper response then a response is
/// generated with the status code 502 or 504.
///
/// The only possible remaining error is if the body of the request was already extracted. Since
/// this would be a logic error, it is acceptable to unwrap it.
pub fn full_proxy<A>(request: &Request, config: ProxyConfig<A>) -> Result<Response, FullProxyError>
where
    A: ToSocketAddrs,
{
    match proxy(request, config) {
        Ok(r) => Ok(r),
        Err(ProxyError::IoError(_)) => Ok(Response::text("Gateway Time-out").with_status_code(504)),
        Err(ProxyError::HttpParseError) => Ok(Response::text("Bad Gateway").with_status_code(502)),
        Err(ProxyError::BodyAlreadyExtracted) => Err(FullProxyError::BodyAlreadyExtracted),
    }
}

#[cfg(test)]
mod tests {
    use super::{full_proxy, ProxyConfig};
    use std::io::{Read, Write};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;
    use Server;

    /// Sends `request` through a rouille server that calls `full_proxy`, and returns the bytes
    /// that the destination server received.
    fn forwarded(request: &[u8]) -> String {
        let backend = TcpListener::bind("127.0.0.1:0").unwrap();
        let backend_addr: SocketAddr = backend.local_addr().unwrap();
        let backend = thread::spawn(move || {
            let (mut socket, _) = backend.accept().unwrap();
            // The proxy keeps the connection open while it waits for the response.
            socket
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let mut received = Vec::new();
            let _ = socket.read_to_end(&mut received);
            socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
            String::from_utf8(received).unwrap()
        });

        let server = Server::new("127.0.0.1:0", move |request| {
            full_proxy(
                request,
                ProxyConfig {
                    addr: backend_addr,
                    replace_host: None,
                },
            )
            .unwrap()
        })
        .unwrap();
        let server_addr = server.server_addr();
        let (_handle, stop) = server.stoppable();
        let mut client = TcpStream::connect(server_addr).unwrap();
        client.write_all(request).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let received = backend.join().unwrap();
        let _ = stop.send(());
        received
    }

    // CVE-2026-67181: the body was sent decoded but with the `Transfer-Encoding` of the client, so
    // the content of a chunk could end the body and start another request.
    #[test]
    fn chunked_body_is_chunked_again() {
        let received = forwarded(
            b"POST / HTTP/1.1\r\nHost: a\r\ntransfer-encoding: chunked\r\nConnection: close\r\n\r\n\
              1f\r\n0\r\n\r\nGET /smuggled HTTP/1.1\r\n\r\n\r\n0\r\n\r\n",
        );
        let (head, body) = received.split_at(received.find("\r\n\r\n").unwrap() + 4);
        assert_eq!(head.to_lowercase().matches("transfer-encoding").count(), 1);
        assert!(head.contains("Transfer-Encoding: chunked\r\n"));
        assert!(!head.to_lowercase().contains("content-length"));
        assert_eq!(
            body,
            "1f\r\n0\r\n\r\nGET /smuggled HTTP/1.1\r\n\r\n\r\n0\r\n\r\n"
        );
    }

    #[test]
    fn other_transfer_codings_are_kept() {
        let received = forwarded(
            b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: gzip, chunked\r\n\r\n\
              3\r\nabc\r\n0\r\n\r\n",
        );
        assert!(received.contains("\r\nTransfer-Encoding: gzip, chunked\r\n"));
        assert!(received.ends_with("\r\n\r\n3\r\nabc\r\n0\r\n\r\n"));
    }

    #[test]
    fn content_length_body_is_forwarded() {
        let received = forwarded(b"POST / HTTP/1.1\r\nHost: a\r\ncontent-length: 5\r\n\r\nhello");
        assert_eq!(received.to_lowercase().matches("content-length").count(), 1);
        assert!(received.contains("\r\nContent-Length: 5\r\n"));
        assert!(received.ends_with("\r\n\r\nhello"));
    }

    // With `Connection: upgrade` tiny-http gives access to everything that follows the headers.
    #[test]
    fn bytes_after_a_request_without_body_are_not_forwarded() {
        let received = forwarded(
            b"GET / HTTP/1.1\r\nHost: a\r\nConnection: upgrade\r\n\r\n\
              GET /smuggled HTTP/1.1\r\n\r\n",
        );
        assert!(received.ends_with("\r\n\r\n"));
        assert!(!received.contains("smuggled"));
    }
}

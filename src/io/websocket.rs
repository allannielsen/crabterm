//! Minimal RFC 6455 WebSocket server-side protocol: handshake and framing.
//!
//! No I/O happens here, so everything is plain functions over byte slices.
//! SHA-1 and base64 are implemented locally (only needed for the handshake's
//! `Sec-WebSocket-Accept`) to avoid pulling in a dependency.

/// Upper bound for the HTTP upgrade request.
const MAX_HEADER_SIZE: usize = 8 * 1024;

/// Upper bound for a single client frame payload. Clients send keystrokes, so
/// this is generous; it only exists to bound memory use.
const MAX_PAYLOAD_SIZE: usize = 1024 * 1024;

pub const OPCODE_CONTINUATION: u8 = 0x0;
pub const OPCODE_TEXT: u8 = 0x1;
pub const OPCODE_BINARY: u8 = 0x2;
pub const OPCODE_CLOSE: u8 = 0x8;
pub const OPCODE_PING: u8 = 0x9;
pub const OPCODE_PONG: u8 = 0xA;

pub const CLOSE_GOING_AWAY: u16 = 1001;
pub const CLOSE_PROTOCOL_ERROR: u16 = 1002;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];

    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }

        for (hv, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *hv = hv.wrapping_add(v);
        }
    }

    let mut out = [0u8; 20];
    for (chunk, v) in out.chunks_exact_mut(4).zip(h) {
        chunk.copy_from_slice(&v.to_be_bytes());
    }
    out
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | (*chunk.get(2).unwrap_or(&0) as u32);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn accept_key(client_key: &str) -> String {
    base64(&sha1(format!("{}{}", client_key, WS_GUID).as_bytes()))
}

#[derive(Debug, PartialEq)]
pub enum Handshake {
    /// The request header is not complete yet.
    Incomplete,
    /// A valid upgrade request. `response` is the complete HTTP reply to send
    /// and `consumed` the number of request bytes used (anything after that
    /// already belongs to the frame stream).
    Complete { response: String, consumed: usize },
    /// Not a valid WebSocket upgrade request.
    Invalid(&'static str),
}

/// Whether the comma separated header value contains `token` (ignoring case).
fn has_token(value: &str, token: &str) -> bool {
    value
        .split(',')
        .any(|t| t.trim().eq_ignore_ascii_case(token))
}

pub fn parse_handshake(buf: &[u8]) -> Handshake {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if buf.len() > MAX_HEADER_SIZE {
            Handshake::Invalid("request header too large")
        } else {
            Handshake::Incomplete
        };
    };

    let Ok(head) = std::str::from_utf8(&buf[..end]) else {
        return Handshake::Invalid("request header is not valid UTF-8");
    };

    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or("").split_whitespace();
    if request_line.next() != Some("GET") {
        return Handshake::Invalid("method is not GET");
    }
    if request_line.nth(1) != Some("HTTP/1.1") {
        return Handshake::Invalid("version is not HTTP/1.1");
    }

    let mut upgrade = false;
    let mut connection = false;
    let mut version_ok = false;
    let mut key: Option<&str> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Handshake::Invalid("malformed header line");
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "upgrade" => upgrade |= has_token(value, "websocket"),
            "connection" => connection |= has_token(value, "upgrade"),
            "sec-websocket-version" => version_ok |= value == "13",
            "sec-websocket-key" => key = Some(value),
            _ => {}
        }
    }

    if !upgrade || !connection {
        return Handshake::Invalid("not an upgrade request");
    }
    if !version_ok {
        return Handshake::Invalid("unsupported Sec-WebSocket-Version");
    }
    let Some(key) = key.filter(|k| !k.is_empty()) else {
        return Handshake::Invalid("missing Sec-WebSocket-Key");
    };

    Handshake::Complete {
        response: format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {}\r\n\r\n",
            accept_key(key)
        ),
        consumed: end + 4,
    }
}

/// HTTP reply for requests that are not valid WebSocket upgrades.
pub const BAD_REQUEST_RESPONSE: &str =
    "HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

/// Encode an unmasked (server to client) frame with FIN set.
pub fn encode_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x80 | opcode);
    match payload.len() {
        n if n < 126 => frame.push(n as u8),
        n if n <= u16::MAX as usize => {
            frame.push(126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            frame.push(127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    frame
}

/// Close frame carrying a status code.
pub fn encode_close(code: u16) -> Vec<u8> {
    encode_frame(OPCODE_CLOSE, &code.to_be_bytes())
}

#[derive(Debug, PartialEq)]
pub struct Frame {
    pub opcode: u8,
    /// Unmasked payload.
    pub payload: Vec<u8>,
}

/// Incremental decoder for the client-to-server frame stream.
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Return the next complete frame, `Ok(None)` if more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, &'static str> {
        if self.buf.len() < 2 {
            return Ok(None);
        }

        let (b0, b1) = (self.buf[0], self.buf[1]);
        let fin = b0 & 0x80 != 0;
        let opcode = b0 & 0x0F;
        let masked = b1 & 0x80 != 0;

        if b0 & 0x70 != 0 {
            return Err("reserved bits set");
        }
        if !matches!(
            opcode,
            OPCODE_CONTINUATION
                | OPCODE_TEXT
                | OPCODE_BINARY
                | OPCODE_CLOSE
                | OPCODE_PING
                | OPCODE_PONG
        ) {
            return Err("unknown opcode");
        }
        if !masked {
            return Err("client frame is not masked");
        }

        let (len, len_bytes) = match b1 & 0x7F {
            126 => {
                if self.buf.len() < 4 {
                    return Ok(None);
                }
                (u16::from_be_bytes([self.buf[2], self.buf[3]]) as u64, 2)
            }
            127 => {
                if self.buf.len() < 10 {
                    return Ok(None);
                }
                let mut b = [0u8; 8];
                b.copy_from_slice(&self.buf[2..10]);
                (u64::from_be_bytes(b), 8)
            }
            n => (n as u64, 0),
        };

        if opcode >= OPCODE_CLOSE && (!fin || len > 125) {
            return Err("invalid control frame");
        }
        if len > MAX_PAYLOAD_SIZE as u64 {
            return Err("frame too large");
        }

        let len = len as usize;
        let mask_at = 2 + len_bytes;
        let payload_at = mask_at + 4;
        if self.buf.len() < payload_at + len {
            return Ok(None);
        }

        let mask = [
            self.buf[mask_at],
            self.buf[mask_at + 1],
            self.buf[mask_at + 2],
            self.buf[mask_at + 3],
        ];
        let payload = self.buf[payload_at..payload_at + len]
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ mask[i % 4])
            .collect();
        self.buf.drain(..payload_at + len);

        Ok(Some(Frame { opcode, payload }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{:02x}", x)).collect()
    }

    /// Build a masked client frame (what a browser sends).
    fn client_frame(opcode: u8, fin: bool, payload: &[u8]) -> Vec<u8> {
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let mut f = vec![if fin { 0x80 } else { 0 } | opcode];
        match payload.len() {
            n if n < 126 => f.push(0x80 | n as u8),
            n if n <= u16::MAX as usize => {
                f.push(0x80 | 126);
                f.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                f.push(0x80 | 127);
                f.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        f.extend_from_slice(&mask);
        f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        f
    }

    #[test]
    fn sha1_vectors() {
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn accept_key_rfc_example() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn handshake_complete() {
        let req = "GET /chat HTTP/1.1\r\nHost: x\r\nUpgrade: WebSocket\r\n\
                   Connection: keep-alive, Upgrade\r\n\
                   Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                   Sec-WebSocket-Version: 13\r\n\r\nEXTRA";
        match parse_handshake(req.as_bytes()) {
            Handshake::Complete { response, consumed } => {
                assert!(response.starts_with("HTTP/1.1 101"));
                assert!(
                    response.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n")
                );
                assert!(response.ends_with("\r\n\r\n"));
                assert_eq!(&req.as_bytes()[consumed..], b"EXTRA");
            }
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn handshake_incomplete_and_invalid() {
        assert_eq!(
            parse_handshake(b"GET / HTTP/1.1\r\nHost"),
            Handshake::Incomplete
        );
        assert!(matches!(
            parse_handshake(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"),
            Handshake::Invalid(_)
        ));
        assert!(matches!(
            parse_handshake(b"POST / HTTP/1.1\r\n\r\n"),
            Handshake::Invalid(_)
        ));
        assert!(matches!(
            parse_handshake(&vec![b'a'; MAX_HEADER_SIZE + 1]),
            Handshake::Invalid(_)
        ));
    }

    #[test]
    fn encode_lengths() {
        assert_eq!(encode_frame(OPCODE_BINARY, b"hi"), [0x82, 2, b'h', b'i']);

        let f = encode_frame(OPCODE_BINARY, &[0u8; 300]);
        assert_eq!(&f[..4], [0x82, 126, 0x01, 0x2C]);
        assert_eq!(f.len(), 4 + 300);

        let f = encode_frame(OPCODE_BINARY, &vec![0u8; 70_000]);
        assert_eq!(&f[..2], [0x82, 127]);
        assert_eq!(u64::from_be_bytes(f[2..10].try_into().unwrap()), 70_000);
        assert_eq!(f.len(), 10 + 70_000);

        assert_eq!(encode_close(CLOSE_GOING_AWAY), [0x88, 2, 0x03, 0xE9]);
    }

    #[test]
    fn decode_rfc_masked_hello() {
        // Example from RFC 6455 section 5.7.
        let mut d = FrameDecoder::default();
        d.push(&[
            0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58,
        ]);
        assert_eq!(
            d.next_frame(),
            Ok(Some(Frame {
                opcode: OPCODE_TEXT,
                payload: b"Hello".to_vec()
            }))
        );
        assert_eq!(d.next_frame(), Ok(None));
    }

    #[test]
    fn decode_byte_by_byte_and_back_to_back() {
        let mut wire = client_frame(OPCODE_BINARY, true, b"one");
        wire.extend(client_frame(OPCODE_BINARY, true, &[7u8; 200]));
        wire.extend(client_frame(OPCODE_PING, true, b"p"));

        let mut d = FrameDecoder::default();
        let mut frames = Vec::new();
        for b in wire {
            d.push(&[b]);
            while let Some(f) = d.next_frame().unwrap() {
                frames.push(f);
            }
        }
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].payload, b"one");
        assert_eq!(frames[1].payload, vec![7u8; 200]);
        assert_eq!(frames[2].opcode, OPCODE_PING);
    }

    #[test]
    fn decode_rejects_bad_frames() {
        let mut d = FrameDecoder::default();
        d.push(&[0x82, 0x01, b'x']); // unmasked
        assert!(d.next_frame().is_err());

        let mut d = FrameDecoder::default();
        d.push(&client_frame(OPCODE_PING, false, b"x")); // fragmented control
        assert!(d.next_frame().is_err());

        let mut d = FrameDecoder::default();
        d.push(&client_frame(OPCODE_PING, true, &[0u8; 126])); // oversize control
        assert!(d.next_frame().is_err());

        let mut d = FrameDecoder::default();
        d.push(&client_frame(0x3, true, b"x")); // reserved opcode
        assert!(d.next_frame().is_err());

        let mut d = FrameDecoder::default();
        let mut f = client_frame(OPCODE_BINARY, true, b"x");
        f[0] |= 0x40; // RSV1
        d.push(&f);
        assert!(d.next_frame().is_err());

        let mut d = FrameDecoder::default();
        d.push(&[0x82, 0xFF]);
        d.push(&(MAX_PAYLOAD_SIZE as u64 + 1).to_be_bytes());
        assert!(d.next_frame().is_err());
    }
}

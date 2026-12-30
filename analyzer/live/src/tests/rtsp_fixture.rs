//! Shared loopback for the live service and the probe executable.
use std::{
    io::{BufRead, BufReader, Write},
    time::Duration,
};

pub(super) const AVC: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=rtp\r\nt=0 0\r\na=control:*\r\n\
    m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\na=control:v\r\n";
pub(super) const FULL: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=rtp\r\nt=0 0\r\na=control:*\r\n\
    m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
    a=fmtp:96 profile-level-id=42001e;packetization-mode=1;sprop-parameter-sets=Z0IAHtoFB+Q=,aM48gA==\r\na=control:v\r\n";
pub(super) const SPS: &[u8] = &[0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4];
pub(super) const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
pub(super) const IDR: &[u8] = &[0x65, 0xb8, 0x4a, 0x80];

pub(super) fn send(
    socket: &mut std::net::TcpStream,
    ssrc: u32,
    seq: u16,
    ts: u32,
    marker: bool,
    nal: &[u8],
) {
    let len = u16::try_from(12 + nal.len()).unwrap();
    socket.write_all(&[b'$', 0]).unwrap();
    socket.write_all(&len.to_be_bytes()).unwrap();
    socket
        .write_all(&[0x80, if marker { 0xe0 } else { 0x60 }])
        .unwrap();
    socket.write_all(&seq.to_be_bytes()).unwrap();
    socket.write_all(&ts.to_be_bytes()).unwrap();
    socket.write_all(&ssrc.to_be_bytes()).unwrap();
    socket.write_all(nal).unwrap();
}

pub(super) fn gap(socket: &mut std::net::TcpStream) {
    send(socket, 7, 1, 100, true, SPS);
    send(socket, 7, 2, 200, true, PPS);
    send(socket, 7, 3, 300, true, IDR);
    // At EOF the receiver abandons 4 and discards the ambiguous 5.
    send(socket, 7, 5, 500, true, IDR);
    send(socket, 7, 6, 600, true, IDR);
    send(socket, 7, 7, 700, true, &[0x68, 0xce, 0x0d, 0xc8]);
    send(socket, 7, 8, 800, true, IDR);
    // Signal clean EOF but let the client finish writing loss feedback.
    // Closing a socket with unread interleaved RTCP can send a TCP reset.
    socket.shutdown(std::net::Shutdown::Write).unwrap();
    std::io::copy(socket, &mut std::io::sink()).unwrap();
}

pub(super) fn interleaved_peer(
    sdp: &'static str,
    tracks: u8,
    send: impl FnOnce(&mut std::net::TcpStream) + Send + 'static,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("rtsp://{}/tracks", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket.set_nodelay(true).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut rtsp = BufReader::new(socket);
        for seq in 1..=3 + tracks {
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(rtsp.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let socket = rtsp.get_mut();
            write!(socket, "RTSP/1.0 200 OK\r\nCSeq: {seq}\r\n").unwrap();
            match seq {
                1 => write!(socket, "\r\n"),
                2 => write!(
                    socket,
                    "Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                    sdp.len()
                ),
                seq if seq <= tracks + 2 => {
                    let ch = (seq - 3) * 2;
                    write!(
                        socket,
                        "Session: live\r\nTransport: RTP/AVP/TCP;unicast;interleaved={ch}-{}\r\n\r\n",
                        ch + 1
                    )
                }
                _ => write!(socket, "Session: live\r\n\r\n"),
            }
            .unwrap();
        }
        send(rtsp.get_mut());
    });
    (url, server)
}

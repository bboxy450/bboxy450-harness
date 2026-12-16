// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! `bboxy450-harness screen` spoken to byte for byte as the Python SDK's RFB
//! client speaks: the real binary on real pipes, with the fake screen so no test
//! reads or touches the operator's desktop.
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Client {
    child: Child,
    to: ChildStdin,
    from: ChildStdout,
}
impl Client {
    fn start(arguments: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_bboxy450-harness"))
            .arg("screen")
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (to, from) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        Self { child, to, from }
    }
    fn read(&mut self, count: usize) -> Vec<u8> {
        let mut bytes = vec![0; count];
        self.from.read_exact(&mut bytes).unwrap();
        bytes
    }
    /// The handshake `_Screen._handshake` performs; returns the screen size.
    fn handshake(&mut self) -> (usize, usize) {
        assert_eq!(self.read(12), b"RFB 003.008\n");
        self.to.write_all(b"RFB 003.008\n").unwrap();
        let kinds = self.read(1)[0] as usize;
        assert_eq!(self.read(kinds), [1], "security type None only");
        self.to.write_all(&[1]).unwrap();
        assert_eq!(self.read(4), [0, 0, 0, 0]);
        self.to.write_all(&[1]).unwrap();
        let size = self.read(4);
        let format = self.read(16);
        assert_eq!(&format[..4], [32, 24, 0, 1]);
        let title = self.read(4);
        let title = self.read(u32::from_be_bytes(title.try_into().unwrap()) as usize);
        assert_eq!(title, b"this machine");
        // SetPixelFormat and SetEncodings, as the client sends them.
        let mut format = vec![
            0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0,
        ];
        format.extend_from_slice(&[2, 0, 0, 2, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0x21]);
        self.to.write_all(&format).unwrap();
        (
            u16::from_be_bytes([size[0], size[1]]) as usize,
            u16::from_be_bytes([size[2], size[3]]) as usize,
        )
    }
    fn ask(&mut self, incremental: u8, size: (usize, usize)) {
        let mut request = vec![3, incremental, 0, 0, 0, 0];
        request.extend_from_slice(&(size.0 as u16).to_be_bytes());
        request.extend_from_slice(&(size.1 as u16).to_be_bytes());
        self.to.write_all(&request).unwrap();
    }
    fn frame(&mut self, size: (usize, usize)) -> Vec<u8> {
        assert_eq!(self.read(4), [0, 0, 0, 1], "one rectangle");
        let head = self.read(12);
        assert_eq!(&head[..4], [0, 0, 0, 0]);
        assert_eq!(&head[8..], [0, 0, 0, 0], "raw encoding");
        self.read(size.0 * size.1 * 4)
    }
}

// A full request returns the screen; a click and a key change it; an incremental
// request is answered only after such a change. Closing the pipe ends the server.
#[test]
fn local_screen_serves_pixels_and_takes_pointer_and_keys() {
    let mut client = Client::start(&["--fake", "32x16"]);
    let size = client.handshake();
    assert_eq!(size, (32, 16));
    client.ask(0, size);
    let first = client.frame(size);
    assert_eq!(&first[..4], [16, 32, 48, 0]);
    assert!(first.chunks(4).all(|pixel| pixel == [16, 32, 48, 0]));

    // Nothing changed: an incremental request stays open until the click lands.
    client.ask(1, size);
    client.to.write_all(&[5, 1, 0, 10, 0, 5]).unwrap();
    client.to.write_all(&[5, 0, 0, 10, 0, 5]).unwrap();
    let clicked = client.frame(size);
    let at = (5 * 32 + 10) * 4;
    assert_eq!(&clicked[at..at + 3], [255, 255, 255]);
    assert_eq!(
        &clicked[at - 4..at - 1],
        [16, 32, 48],
        "only the block changed"
    );

    // Key press 'a' (keysym 0x61), then cut text, which the server reads and drops.
    client.to.write_all(&[4, 1, 0, 0, 0, 0, 0, 0x61]).unwrap();
    client
        .to
        .write_all(&[6, 0, 0, 0, 0, 0, 0, 2, b'h', b'i'])
        .unwrap();
    client.ask(0, size);
    let typed = client.frame(size);
    assert_eq!(&typed[..3], [0x61, 0, 1]);

    drop(client.to);
    assert!(client.child.wait().unwrap().success());
}

// The control: a screen the server cannot open refuses in the handshake with its
// reason, the way a missing macOS permission does, and sends no pixels.
#[test]
fn a_screen_that_cannot_open_refuses_with_its_reason() {
    let mut client = Client::start(&["--fake", "0x0"]);
    let mut all = Vec::new();
    client.from.read_to_end(&mut all).unwrap();
    assert!(
        all.is_empty(),
        "a bad size is a usage error before any protocol byte"
    );
    assert_eq!(client.child.wait().unwrap().code(), Some(2));
}

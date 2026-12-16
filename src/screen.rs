// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! `bboxy450-harness screen`: this machine's own screen as an RFB 3.8 server
//! (RFC 6143) on stdin and stdout. `desktop.local()` in the Python SDK starts it
//! and speaks to it with the client it already uses for remote desktops, so a
//! local screen is one more target and no port is opened.
//!
//! Inspired by OpenAI's Codex Computer Use helper (read as strings and imports
//! only): one process that holds the OS permissions captures the screen and posts
//! the input, and the agent never touches the OS itself. No code or text copied.
//! The protocol is written from RFC 6143.

use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

/// What the server needs from a screen. Pixels are rows of R, G, B, unused.
pub trait Screen {
    fn size(&self) -> (u16, u16);
    fn frame(&mut self) -> Result<Vec<u8>, String>;
    /// RFB button mask: 1 left, 2 middle, 4 right, 8/16 wheel up/down, 32/64 left/right.
    fn pointer(&mut self, x: u16, y: u16, buttons: u8);
    /// An X11 keysym, pressed or released.
    fn key(&mut self, keysym: u32, down: bool);
}

/// A screen with no OS behind it, for tests: a press of the left button paints a
/// white 4x4 block there, and a key press writes its keysym into the first pixel.
pub struct Fake {
    width: u16,
    height: u16,
    pixels: Vec<u8>,
}
impl Fake {
    pub fn new(width: u16, height: u16) -> Self {
        let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..width as usize * height as usize {
            pixels.extend_from_slice(&[16, 32, 48, 0]);
        }
        Self {
            width,
            height,
            pixels,
        }
    }
}
impl Screen for Fake {
    fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }
    fn frame(&mut self) -> Result<Vec<u8>, String> {
        Ok(self.pixels.clone())
    }
    fn pointer(&mut self, x: u16, y: u16, buttons: u8) {
        if buttons & 1 == 0 {
            return;
        }
        for row in y..(y + 4).min(self.height) {
            for column in x..(x + 4).min(self.width) {
                let at = (row as usize * self.width as usize + column as usize) * 4;
                self.pixels[at..at + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
    }
    fn key(&mut self, keysym: u32, down: bool) {
        if down {
            self.pixels[..3].copy_from_slice(&[keysym as u8, (keysym >> 8) as u8, 1]);
        }
    }
}

enum Message {
    Update { incremental: bool },
    Key { keysym: u32, down: bool },
    Pointer { x: u16, y: u16, buttons: u8 },
    Closed,
}

fn exact(input: &mut impl Read, count: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; count];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Client messages after the handshake; anything RFB 3.8 does not define ends the link.
fn read_messages(mut input: impl Read, messages: mpsc::Sender<Message>) {
    let mut next = || -> io::Result<Option<Message>> {
        let kind = exact(&mut input, 1)?[0];
        Ok(match kind {
            // SetPixelFormat: the one format served is the one our client asks for.
            0 => {
                exact(&mut input, 19)?;
                None
            }
            2 => {
                let head = exact(&mut input, 3)?;
                exact(
                    &mut input,
                    4 * u16::from_be_bytes([head[1], head[2]]) as usize,
                )?;
                None
            }
            3 => Some(Message::Update {
                incremental: exact(&mut input, 9)?[0] != 0,
            }),
            4 => {
                let body = exact(&mut input, 7)?;
                Some(Message::Key {
                    down: body[0] != 0,
                    keysym: u32::from_be_bytes([body[3], body[4], body[5], body[6]]),
                })
            }
            5 => {
                let body = exact(&mut input, 5)?;
                Some(Message::Pointer {
                    buttons: body[0],
                    x: u16::from_be_bytes([body[1], body[2]]),
                    y: u16::from_be_bytes([body[3], body[4]]),
                })
            }
            6 => {
                let head = exact(&mut input, 7)?;
                let length = u32::from_be_bytes([head[3], head[4], head[5], head[6]]);
                io::copy(&mut (&mut input).take(length as u64), &mut io::sink())?;
                None
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        })
    };
    loop {
        match next() {
            Ok(Some(message)) => {
                if messages.send(message).is_err() {
                    return;
                }
            }
            Ok(None) => {}
            Err(_) => {
                let _ = messages.send(Message::Closed);
                return;
            }
        }
    }
}

fn send_frame(output: &mut impl Write, size: (u16, u16), pixels: &[u8]) -> io::Result<()> {
    let mut head = vec![0, 0, 0, 1, 0, 0, 0, 0];
    head.extend_from_slice(&size.0.to_be_bytes());
    head.extend_from_slice(&size.1.to_be_bytes());
    head.extend_from_slice(&0i32.to_be_bytes());
    output.write_all(&head)?;
    output.write_all(pixels)?;
    output.flush()
}

/// Serve one client until it leaves. `refusal` ends the handshake with its text
/// as the RFB reason, which the client shows as the error.
pub fn serve(
    screen: Result<Box<dyn Screen>, String>,
    mut input: impl Read + Send + 'static,
    mut output: impl Write,
    title: &str,
) -> io::Result<()> {
    output.write_all(b"RFB 003.008\n")?;
    output.flush()?;
    exact(&mut input, 12)?;
    let mut screen = match screen {
        Ok(screen) => screen,
        Err(reason) => {
            output.write_all(&[0])?;
            output.write_all(&(reason.len() as u32).to_be_bytes())?;
            output.write_all(reason.as_bytes())?;
            return output.flush();
        }
    };
    output.write_all(&[1, 1])?; // one security type: None. The parent process is the lock.
    output.flush()?;
    exact(&mut input, 1)?;
    output.write_all(&0u32.to_be_bytes())?;
    output.flush()?;
    exact(&mut input, 1)?;
    let size = screen.size();
    let mut init = Vec::new();
    init.extend_from_slice(&size.0.to_be_bytes());
    init.extend_from_slice(&size.1.to_be_bytes());
    // 32 bits a pixel, depth 24, little-endian, true colour, red in the low byte.
    init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0]);
    init.extend_from_slice(&(title.len() as u32).to_be_bytes());
    init.extend_from_slice(title.as_bytes());
    output.write_all(&init)?;
    output.flush()?;

    let (sender, messages) = mpsc::channel();
    std::thread::spawn(move || read_messages(input, sender));
    let (mut sent, mut waiting): (Option<Vec<u8>>, bool) = (None, false);
    loop {
        match messages.recv_timeout(Duration::from_millis(150)) {
            Ok(Message::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(Message::Key { keysym, down }) => screen.key(keysym, down),
            Ok(Message::Pointer { x, y, buttons }) => {
                screen.pointer(x.min(size.0 - 1), y.min(size.1 - 1), buttons)
            }
            Ok(Message::Update { incremental: true }) => waiting = true,
            Ok(Message::Update { incremental: false }) => {
                let pixels = screen.frame().map_err(io::Error::other)?;
                send_frame(&mut output, size, &pixels)?;
                (sent, waiting) = (Some(pixels), false);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        // An incremental request is answered when the screen differs from what
        // the client last received, and not before.
        if waiting {
            let pixels = screen.frame().map_err(io::Error::other)?;
            if sent.as_ref() != Some(&pixels) {
                send_frame(&mut output, size, &pixels)?;
                (sent, waiting) = (Some(pixels), false);
            }
        }
    }
}

/// `bboxy450-harness screen [--fake WIDTHxHEIGHT]`.
pub fn main(mut arguments: impl Iterator<Item = String>) -> i32 {
    let screen: Result<Box<dyn Screen>, String> = match arguments.next().as_deref() {
        Some("--fake") => match arguments
            .next()
            .and_then(|size| {
                let (w, h) = size.split_once('x')?;
                Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?))
            })
            .filter(|(w, h)| *w > 0 && *h > 0)
        {
            Some((width, height)) => Ok(Box::new(Fake::new(width, height))),
            None => {
                eprintln!("bboxy450-harness screen --fake WIDTHxHEIGHT");
                return 2;
            }
        },
        None => local(),
        Some(_) => {
            eprintln!(
                "bboxy450-harness screen [--fake WIDTHxHEIGHT]: this screen as RFB on stdin and stdout"
            );
            return 2;
        }
    };
    match serve(screen, io::stdin(), io::stdout().lock(), "this machine") {
        Ok(()) => 0,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(error) => {
            eprintln!("bboxy450-harness screen: {error}");
            1
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn local() -> Result<Box<dyn Screen>, String> {
    Err("desktop_local_unsupported: this machine's own screen is served on macOS only; use desktop.up(host) for an X display".into())
}

#[cfg(target_os = "macos")]
fn local() -> Result<Box<dyn Screen>, String> {
    mac::Mac::open().map(|screen| Box::new(screen) as Box<dyn Screen>)
}

#[cfg(target_os = "macos")]
mod mac {
    //! The main display through public CoreGraphics calls, declared here so the
    //! harness links no extra crate. The framebuffer is in points, the unit input
    //! events use, so a pixel of a shot is the coordinate of a click.
    use super::Screen;
    use std::ffi::c_void;
    use std::time::Instant;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Point {
        x: f64,
        y: f64,
    }
    type Ref = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayPixelsWide(display: u32) -> usize;
        fn CGDisplayPixelsHigh(display: u32) -> usize;
        fn CGDisplayCreateImage(display: u32) -> Ref;
        fn CGImageGetWidth(image: Ref) -> usize;
        fn CGImageGetHeight(image: Ref) -> usize;
        fn CGImageGetBytesPerRow(image: Ref) -> usize;
        fn CGImageGetBitsPerPixel(image: Ref) -> usize;
        fn CGImageGetBitmapInfo(image: Ref) -> u32;
        fn CGImageGetDataProvider(image: Ref) -> Ref;
        fn CGDataProviderCopyData(provider: Ref) -> Ref;
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
        fn CGPreflightPostEventAccess() -> bool;
        fn CGRequestPostEventAccess() -> bool;
        fn CGEventCreateMouseEvent(source: Ref, kind: u32, at: Point, button: u32) -> Ref;
        fn CGEventCreateKeyboardEvent(source: Ref, key: u16, down: bool) -> Ref;
        fn CGEventCreateScrollWheelEvent2(
            source: Ref,
            units: u32,
            wheels: u32,
            vertical: i32,
            horizontal: i32,
            depth: i32,
        ) -> Ref;
        fn CGEventKeyboardSetUnicodeString(event: Ref, length: usize, text: *const u16);
        fn CGEventSetIntegerValueField(event: Ref, field: u32, value: i64);
        fn CGEventSetFlags(event: Ref, flags: u64);
        fn CGEventPost(tap: u32, event: Ref);
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDataGetBytePtr(data: Ref) -> *const u8;
        fn CFDataGetLength(data: Ref) -> isize;
        fn CFRelease(object: Ref);
    }

    const SHIFT: u64 = 0x2_0000;
    const CONTROL: u64 = 0x4_0000;
    const OPTION: u64 = 0x8_0000;
    const COMMAND: u64 = 0x10_0000;

    pub struct Mac {
        display: u32,
        width: u16,
        height: u16,
        buttons: u8,
        flags: u64,
        last_press: Option<(Instant, u16, u16, i64)>,
    }

    impl Mac {
        pub fn open() -> Result<Self, String> {
            // SAFETY: plain C calls with no pointers; the request calls only make
            // macOS show its own consent dialog for the responsible application.
            unsafe {
                if !CGPreflightScreenCaptureAccess() {
                    CGRequestScreenCaptureAccess();
                    return Err("desktop_local_permission: macOS has not allowed this app to record the screen. Allow it in System Settings, Privacy & Security, Screen & System Audio Recording, then call desktop.local() again".into());
                }
                if !CGPreflightPostEventAccess() {
                    CGRequestPostEventAccess();
                    return Err("desktop_local_permission: macOS has not allowed this app to control the computer. Allow it in System Settings, Privacy & Security, Accessibility, then call desktop.local() again".into());
                }
                let display = CGMainDisplayID();
                let (width, height) = (CGDisplayPixelsWide(display), CGDisplayPixelsHigh(display));
                if width == 0 || height == 0 || width > 0xffff || height > 0xffff {
                    return Err(format!(
                        "desktop_local_unavailable: the main display reports {width}x{height}"
                    ));
                }
                Ok(Self {
                    display,
                    width: width as u16,
                    height: height as u16,
                    buttons: 0,
                    flags: 0,
                    last_press: None,
                })
            }
        }

        fn post(&self, event: Ref) {
            if event.is_null() {
                return;
            }
            // SAFETY: `event` is a live CGEvent this function owns and releases.
            unsafe {
                CGEventSetFlags(event, self.flags);
                CGEventPost(0, event);
                CFRelease(event);
            }
        }
    }

    /// ANSI virtual key for a character, so shortcuts reach the key they name.
    fn letter_key(character: char) -> Option<u16> {
        const KEYS: &str = "asdfhgzxcv\u{0}bqweryt123465=97-80]ou[ip\u{0}lj'k;\\,/nm.\u{0}\u{0}`";
        let character = character.to_ascii_lowercase();
        KEYS.chars()
            .position(|key| key == character && key != '\u{0}')
            .map(|at| at as u16)
    }

    fn special_key(keysym: u32) -> Option<u16> {
        Some(match keysym {
            0xff0d => 36,
            0xff09 => 48,
            0xff1b => 53,
            0xff08 => 51,
            0xffff => 117,
            0x20 => 49,
            0xff50 => 115,
            0xff51 => 123,
            0xff52 => 126,
            0xff53 => 124,
            0xff54 => 125,
            0xff55 => 116,
            0xff56 => 121,
            0xff57 => 119,
            0xffbe..=0xffc9 => {
                [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111][(keysym - 0xffbe) as usize]
            }
            _ => return None,
        })
    }

    impl Screen for Mac {
        fn size(&self) -> (u16, u16) {
            (self.width, self.height)
        }

        fn frame(&mut self) -> Result<Vec<u8>, String> {
            let (width, height) = (self.width as usize, self.height as usize);
            // SAFETY: the image and its data are created here, read within their
            // reported bounds, and released before returning.
            unsafe {
                let image = CGDisplayCreateImage(self.display);
                if image.is_null() {
                    return Err(
                        "desktop_local_unavailable: macOS returned no image of the main display"
                            .into(),
                    );
                }
                let (wide, high, stride) = (
                    CGImageGetWidth(image),
                    CGImageGetHeight(image),
                    CGImageGetBytesPerRow(image),
                );
                let (bits, info) = (CGImageGetBitsPerPixel(image), CGImageGetBitmapInfo(image));
                let data = CGDataProviderCopyData(CGImageGetDataProvider(image));
                CFRelease(image);
                if data.is_null() {
                    return Err("desktop_local_unavailable: the display image has no pixels".into());
                }
                let bytes = std::slice::from_raw_parts(
                    CFDataGetBytePtr(data),
                    CFDataGetLength(data) as usize,
                );
                let usable =
                    bits == 32 && wide >= width && high >= height && bytes.len() >= stride * high;
                let mut pixels = vec![0u8; width * height * 4];
                if usable {
                    // A Retina image has more pixels than points: sample one per point.
                    let (step_x, step_y) = (wide / width, high / height);
                    // Byte order 32-little stores B, G, R, A; alpha-first stores A, R, G, B.
                    let (red, green, blue) = if info & 0x7000 == 0x2000 {
                        (2, 1, 0)
                    } else if matches!(info & 0x1f, 2 | 4 | 6) {
                        (1, 2, 3)
                    } else {
                        (0, 1, 2)
                    };
                    for row in 0..height {
                        let line = &bytes[row * step_y * stride..];
                        for column in 0..width {
                            let from = column * step_x * 4;
                            let to = (row * width + column) * 4;
                            pixels[to] = line[from + red];
                            pixels[to + 1] = line[from + green];
                            pixels[to + 2] = line[from + blue];
                        }
                    }
                }
                CFRelease(data);
                if usable {
                    Ok(pixels)
                } else {
                    Err(format!(
                        "desktop_local_unavailable: the display image is {wide}x{high} at {bits} bits a pixel, which this server does not read"
                    ))
                }
            }
        }

        fn pointer(&mut self, x: u16, y: u16, buttons: u8) {
            let at = Point {
                x: x as f64,
                y: y as f64,
            };
            let before = std::mem::replace(&mut self.buttons, buttons);
            // (mask bit, CGMouseButton, down, up, dragged) event types.
            let kinds = [
                (1u8, 0u32, 1u32, 2u32, 6u32),
                (4, 1, 3, 4, 7),
                (2, 2, 25, 26, 27),
            ];
            let mut changed = false;
            for (bit, button, down, up, _) in kinds {
                if (before ^ buttons) & bit == 0 {
                    continue;
                }
                changed = true;
                let pressed = buttons & bit != 0;
                let clicks = if pressed {
                    let clicks = match self.last_press {
                        Some((when, px, py, count))
                            if when.elapsed().as_millis() < 400 && px == x && py == y =>
                        {
                            count + 1
                        }
                        _ => 1,
                    };
                    self.last_press = Some((Instant::now(), x, y, clicks));
                    clicks
                } else {
                    self.last_press.map_or(1, |press| press.3)
                };
                // SAFETY: a null source is the documented default event source.
                let event = unsafe {
                    CGEventCreateMouseEvent(
                        std::ptr::null(),
                        if pressed { down } else { up },
                        at,
                        button,
                    )
                };
                if !event.is_null() {
                    // SAFETY: field 1 is kCGMouseEventClickState on a live event.
                    unsafe { CGEventSetIntegerValueField(event, 1, clicks) };
                }
                self.post(event);
            }
            for (bit, vertical, horizontal) in [(8u8, 1, 0), (16, -1, 0), (32, 0, 1), (64, 0, -1)] {
                if buttons & bit != 0 && before & bit == 0 {
                    // SAFETY: line units, two wheels, a null default source.
                    self.post(unsafe {
                        CGEventCreateScrollWheelEvent2(
                            std::ptr::null(),
                            1,
                            2,
                            vertical,
                            horizontal,
                            0,
                        )
                    });
                }
            }
            if !changed {
                let held = kinds.iter().find(|kind| buttons & kind.0 != 0);
                let (kind, button) = held.map_or((5, 0), |kind| (kind.4, kind.1));
                // SAFETY: as above.
                self.post(unsafe { CGEventCreateMouseEvent(std::ptr::null(), kind, at, button) });
            }
        }

        fn key(&mut self, keysym: u32, down: bool) {
            let modifier = match keysym {
                0xffe1 | 0xffe2 => SHIFT,
                0xffe3 | 0xffe4 => CONTROL,
                0xffe9 | 0xffea => OPTION,
                0xffe7 | 0xffe8 | 0xffeb | 0xffec => COMMAND,
                _ => 0,
            };
            if modifier != 0 {
                self.flags = if down {
                    self.flags | modifier
                } else {
                    self.flags & !modifier
                };
                return;
            }
            let character = match keysym {
                0x20..=0xff => char::from_u32(keysym),
                0x0100_0000..=0x0110_ffff => char::from_u32(keysym - 0x0100_0000),
                _ => None,
            };
            let key = special_key(keysym).or_else(|| character.and_then(letter_key));
            if key.is_none() && character.is_none() {
                return;
            }
            // SAFETY: a null default source; the event is released by `post`.
            let event =
                unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), key.unwrap_or(0), down) };
            // A shortcut is the key itself; plain text is the character, whatever
            // the keyboard layout.
            if let Some(character) = character
                && !event.is_null()
                && special_key(keysym).is_none()
                && self.flags & (COMMAND | CONTROL) == 0
            {
                let mut units = [0u16; 2];
                let text = character.encode_utf16(&mut units);
                // SAFETY: `text` points at `len` UTF-16 units alive for this call.
                unsafe { CGEventKeyboardSetUnicodeString(event, text.len(), text.as_ptr()) };
            }
            self.post(event);
        }
    }
}

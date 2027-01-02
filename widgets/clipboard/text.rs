// The text in a picture, to the clipboard: tesseract in the thumbnails' sandbox (no network, no
// files), so nothing leaves the machine.

use std::io::{Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;

use crate::lib::notifySend::notify_send;
use crate::ui::{image, runtime};
use crate::widgets::clipboard::clipboard::{high_fd, on_path, read_output, sandbox};

/// Pixels handed to tesseract at most: a 1440p screen, doubled.
const MAX_PIXELS: usize = 16 << 20;

/// Killed past this: a whole screen of text takes a few seconds.
const MAX_MS: u64 = 30_000;

/// A picture's brightness, row by row.
pub struct Gray {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

/// An RGB(A) pixel's brightness.
pub fn luma(p: [u8; 3]) -> u8 {
    ((p[0] as u32 * 77 + p[1] as u32 * 150 + p[2] as u32 * 29) >> 8) as u8
}

/// As a PGM, the way tesseract reads it best: dark text on a light ground, and twice the size (it
/// expects print at 300 dpi, a screen has about 100) unless that gets too big.
fn pgm(mut g: Gray) -> Vec<u8> {
    if g.px.iter().filter(|&&p| p < 128).count() * 2 > g.px.len() {
        g.px.iter_mut().for_each(|p| *p = 255 - *p);
    }
    let k = if g.px.len() * 4 <= MAX_PIXELS { 2 } else { 1 };
    let mut out = format!("P5\n{} {}\n255\n", g.w * k, g.h * k).into_bytes();
    if k == 1 {
        out.extend(g.px);
        return out;
    }
    out.reserve(g.px.len() * 4);
    // bilinear: each pixel splits in four, three parts itself and one its neighbour's each way
    let near = |i: usize, n: usize| (i / 2, if i.is_multiple_of(2) { (i / 2).saturating_sub(1) } else { (i / 2 + 1).min(n - 1) });
    for y in 0..g.h * 2 {
        let (a, b) = near(y, g.h);
        let (a, b) = (&g.px[a * g.w..][..g.w], &g.px[b * g.w..][..g.w]);
        out.extend((0..g.w * 2).map(|x| {
            let (i, j) = near(x, g.w);
            ((9 * a[i] as u32 + 3 * (a[j] as u32 + b[i] as u32) + b[j] as u32 + 8) / 16) as u8
        }));
    }
    out
}

/// What tesseract printed, without its form feeds or anything else a terminal would act on.
fn clean(out: &[u8]) -> String {
    let text = String::from_utf8_lossy(out);
    let lines: Vec<String> = text.lines().map(|l| l.chars().filter(|c| !c.is_control()).collect::<String>().trim_end().to_string()).collect();
    lines.join("\n").trim_matches('\n').to_string()
}

/// Blocking. None: it couldn't run (no bwrap or tesseract: fails closed).
fn read(g: Gray) -> Option<String> {
    if g.w == 0 || g.px.len() != g.w * g.h {
        return None;
    }
    let exe = on_path("tesseract")?;
    let fd = unsafe { libc::memfd_create(c"flurry-text".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(&pgm(g)).ok()?;
    file.rewind().ok()?;
    let input = high_fd(file.as_raw_fd())?;
    let filter = high_fd(crate::lib::seccomp::memfd(crate::lib::seccomp::Profile::Untrusted).ok()?.as_raw_fd())?;
    let (i, f) = (input.as_raw_fd(), filter.as_raw_fd());
    let mut cmd = sandbox(&exe);
    // the page split into blocks and columns; runs of spaces kept (code, tables)
    cmd.args(["-", "-", "--dpi", "200", "-c", "preserve_interword_spaces=1"]);
    unsafe {
        cmd.pre_exec(move || {
            // dup2 clears close-on-exec: bwrap reads the filter, tesseract the picture
            if libc::dup2(i, 0) < 0 || libc::dup2(f, 4) < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        });
    }
    read_output(cmd, MAX_MS).map(|out| clean(&out))
}

/// Copies the text in the picture `gray` makes (on a worker), and says so.
pub fn copy_text(gray: impl FnOnce() -> Option<Gray> + Send + 'static) {
    runtime::spawn(async move {
        let text = runtime::blocking(move || read(gray()?)).await.flatten();
        // locked meanwhile: the lock wiped the clipboard history
        if crate::widgets::lockscreen::lockscreen::locked().peek() {
            return;
        }
        let (icon, title) = match &text {
            Some(t) if t.is_empty() => ("warning", "No text found"),
            Some(t) => {
                crate::lib::clipboard::copy(t);
                ("copy", "Text copied")
            }
            None => ("warning", "Can't read text"),
        };
        notify_send("Screenshot", icon, title, vec![]);
    });
}

/// The same for an image file of the history.
pub fn copy_file_text(path: String) {
    copy_text(move || {
        let bytes = std::fs::read(path).ok()?;
        let (w, h) = image::dims(&bytes)?;
        let px = image::decode_into(&bytes, MAX_PIXELS as u64, |w, h| (w, h), |w, h| Some(vec![0u8; w as usize * h as usize * 4]))?;
        Some(Gray { w: w as usize, h: h as usize, px: px.as_chunks::<4>().0.iter().map(|p| luma([p[0], p[1], p[2]])).collect() })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_for_tesseract() {
        // light text on dark is turned around, and doubled with its edges softened
        let out = pgm(Gray { w: 3, h: 1, px: vec![0, 0, 255] });
        assert_eq!(out, [&b"P5\n6 2\n255\n"[..], &[255, 255, 255, 191, 64, 0].repeat(2)].concat());
        // too big to double
        let big = pgm(Gray { w: MAX_PIXELS / 2, h: 1, px: vec![255; MAX_PIXELS / 2] });
        assert!(big.starts_with(format!("P5\n{} 1\n", MAX_PIXELS / 2).as_bytes()));
        assert_eq!(luma([255, 255, 255]), 255);
        assert_eq!(clean(b"\n  a b \x1b[31m \r\n\nc\n\x0c"), "  a b [31m\n\nc");
    }
}

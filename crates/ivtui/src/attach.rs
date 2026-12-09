//! Images attached to the message being written.
//!
//! Each attachment puts a token, `[image #N]`, at the cursor. The token is
//! the attachment: deleting it drops the image, and the images sent are
//! those whose tokens the message still holds, numbered again in the order
//! they appear, so the text the model reads refers to them by position.
//!
//! Images come from the clipboard (Ctrl+V, or a paste with no text, which is
//! what a terminal sends when the clipboard holds only an image), or from a
//! paste that is the path of an image file, as dropping a file on a terminal
//! sends.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ivllm::Image;
use tokio::process::Command;

/// The largest image attached, in bytes. Providers' limits run lower (e.g.
/// 5 MB on Anthropic's API), and they report it.
const MAX_BYTES: usize = 20 << 20;

/// How long the clipboard helper may take.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The images attached to the message being written.
#[derive(Debug, Default)]
pub(crate) struct Attachments {
    images: Vec<(usize, Image)>,
}

impl Attachments {
    /// Attaches `image` to a message whose text is `text`, and returns the
    /// token to insert for it. Images whose tokens `text` no longer holds
    /// are dropped first, so numbering restarts with each message.
    pub(crate) fn add(&mut self, text: &str, image: Image) -> String {
        self.images
            .retain(|(number, _)| text.contains(&token(*number)));
        let number = self
            .images
            .iter()
            .map(|(number, _)| number + 1)
            .max()
            .unwrap_or(1);
        self.images.push((number, image));
        token(number)
    }

    /// Returns the images `text` refers to, in the order their tokens first
    /// appear, and `text` with its tokens numbered by that order. The
    /// images stay attached until a message without their tokens adds one.
    pub(crate) fn resolve(&self, text: &str) -> (String, Vec<Image>) {
        let mut found: Vec<(usize, &(usize, Image))> = self
            .images
            .iter()
            .filter_map(|entry| text.find(&token(entry.0)).map(|at| (at, entry)))
            .collect();
        found.sort_unstable_by_key(|(at, _)| *at);
        // Renumber through placeholders, so `#2 → #1` can't then match a
        // `#1 → #2`.
        let mut text = text.to_owned();
        for (index, (_, (number, _))) in found.iter().enumerate() {
            text = text.replace(&token(*number), &format!("\u{0}{index}\u{0}"));
        }
        for index in 0..found.len() {
            text = text.replace(&format!("\u{0}{index}\u{0}"), &token(index + 1));
        }
        let images = found
            .into_iter()
            .map(|(_, (_, image))| image.clone())
            .collect();
        (text, images)
    }
}

fn token(number: usize) -> String {
    format!("[image #{number}]")
}

/// Encodes `bytes` as an image, if they're in a format providers take.
pub(crate) fn encode(bytes: &[u8]) -> anyhow::Result<Image> {
    let media_type = sniff(bytes)
        .context("not a PNG, JPEG, GIF or WebP image; those are the formats providers take")?;
    anyhow::ensure!(
        bytes.len() <= MAX_BYTES,
        "the image is {} MB; the most attached is {} MB",
        bytes.len() >> 20,
        MAX_BYTES >> 20
    );
    Ok(Image {
        media_type: media_type.to_owned(),
        data: STANDARD.encode(bytes),
    })
}

/// Returns the media type of the image in `bytes`, from its magic number.
fn sniff(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

// MARK: Pasted paths

/// Returns the image file a paste names, if it names one: a path, as
/// terminals paste a dropped file, perhaps quoted, with escaped spaces, or
/// as a `file://` URL.
pub(crate) fn pasted_path(text: &str) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() || text.contains('\n') {
        return None;
    }
    let unquoted = ['\'', '"']
        .iter()
        .find_map(|quote| text.strip_prefix(*quote)?.strip_suffix(*quote))
        .unwrap_or(text);
    let unescaped = if unquoted.contains('\\') {
        let mut path = String::with_capacity(unquoted.len());
        let mut chars = unquoted.chars();
        while let Some(char) = chars.next() {
            path.push(if char == '\\' { chars.next()? } else { char });
        }
        path
    } else {
        unquoted.to_owned()
    };
    let path = unescaped.strip_prefix("file://").unwrap_or(&unescaped);
    let path = match path.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var_os("HOME")?).join(rest),
        None => PathBuf::from(path),
    };
    (has_image_extension(&path) && path.is_absolute() && path.is_file()).then_some(path)
}

fn has_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["png", "jpg", "jpeg", "gif", "webp"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

// MARK: The clipboard

/// Reads an image from the system clipboard, or `None` if it holds none.
pub(crate) async fn clipboard() -> anyhow::Result<Option<Vec<u8>>> {
    tokio::time::timeout(TIMEOUT, read_clipboard())
        .await
        .context("the clipboard took too long to read")?
}

/// macOS: AppleScript coerces the clipboard to PNG, converting the TIFF
/// that screenshots copy, and prints it as `«data PNGf<hex>»`.
#[cfg(target_os = "macos")]
async fn read_clipboard() -> anyhow::Result<Option<Vec<u8>>> {
    let output = Command::new("osascript")
        .args(["-e", "the clipboard as «class PNGf»"])
        .output()
        .await
        .context("running osascript")?;
    // It fails when the clipboard can't be coerced: it holds no image.
    if !output.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let hex = text
        .trim()
        .strip_prefix("«data PNGf")
        .and_then(|rest| rest.strip_suffix('»'))
        .context("osascript printed something other than PNG data")?;
    decode_hex(hex).map(Some)
}

/// Linux and the BSDs: `wl-paste` under Wayland, else `xclip`.
#[cfg(not(target_os = "macos"))]
async fn read_clipboard() -> anyhow::Result<Option<Vec<u8>>> {
    let (program, list, read): (&str, &[&str], fn(&str) -> Vec<String>) =
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            ("wl-paste", &["--list-types"], |kind| {
                vec!["--no-newline".into(), "--type".into(), kind.into()]
            })
        } else {
            (
                "xclip",
                &["-selection", "clipboard", "-t", "TARGETS", "-o"],
                |kind| {
                    ["-selection", "clipboard", "-t", kind, "-o"]
                        .map(str::to_owned)
                        .to_vec()
                },
            )
        };
    let types = Command::new(program)
        .args(list)
        .output()
        .await
        .with_context(|| format!("running {program}; install it to paste images"))?;
    let types = String::from_utf8_lossy(&types.stdout);
    let Some(kind) = Image::MEDIA_TYPES
        .iter()
        .find(|kind| types.lines().any(|line| line.trim() == **kind))
    else {
        return Ok(None);
    };
    let output = Command::new(program)
        .args(read(kind))
        .output()
        .await
        .with_context(|| format!("running {program}"))?;
    anyhow::ensure!(
        output.status.success(),
        "{program} failed to read the clipboard"
    );
    Ok(Some(output.stdout))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn decode_hex(hex: &str) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(hex.len().is_multiple_of(2), "odd-length hex");
    (0..hex.len())
        .step_by(2)
        .map(|at| {
            u8::from_str_radix(hex.get(at..at + 2).context("non-ASCII hex")?, 16).context("bad hex")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(tag: &str) -> Image {
        Image {
            media_type: "image/png".to_owned(),
            data: tag.to_owned(),
        }
    }

    fn data(images: &[Image]) -> Vec<&str> {
        images.iter().map(|image| image.data.as_str()).collect()
    }

    #[test]
    fn tokens_number_from_one_and_restart_once_dropped() {
        let mut attachments = Attachments::default();
        assert_eq!(attachments.add("", image("a")), "[image #1]");
        assert_eq!(attachments.add("x [image #1]", image("b")), "[image #2]");
        // The message was cleared: its images go with it.
        assert_eq!(attachments.add("", image("c")), "[image #1]");
        let (text, images) = attachments.resolve("see [image #1]");
        assert_eq!(text, "see [image #1]");
        assert_eq!(data(&images), ["c"]);
    }

    #[test]
    fn resolve_sends_referenced_images_renumbered_in_order() {
        let mut attachments = Attachments::default();
        attachments.add("", image("a"));
        attachments.add("[image #1]", image("b"));
        attachments.add("[image #1][image #2]", image("c"));
        // #1 was deleted; #3 comes before #2.
        let (text, images) = attachments.resolve("[image #3] then [image #2], again [image #3]");
        assert_eq!(text, "[image #1] then [image #2], again [image #1]");
        assert_eq!(data(&images), ["c", "b"]);
    }

    #[test]
    fn resolve_leaves_tokens_it_did_not_make() {
        let attachments = Attachments::default();
        let (text, images) = attachments.resolve("typed [image #4] by hand");
        assert_eq!(text, "typed [image #4] by hand");
        assert!(images.is_empty());
    }

    #[test]
    fn encode_sniffs_formats() {
        assert_eq!(
            encode(b"\x89PNG\r\n\x1a\n").unwrap().media_type,
            "image/png"
        );
        assert_eq!(
            encode(b"\xff\xd8\xff\xe0").unwrap().media_type,
            "image/jpeg"
        );
        assert_eq!(encode(b"GIF89a").unwrap().media_type, "image/gif");
        assert_eq!(
            encode(b"RIFF\0\0\0\0WEBPVP8 ").unwrap().media_type,
            "image/webp"
        );
        assert!(encode(b"II*\0").is_err(), "TIFF isn't taken");
        assert_eq!(encode(b"GIF89a").unwrap().data, "R0lGODlh");
    }

    #[test]
    fn pasted_paths_unquote_and_unescape() {
        let dir = std::env::temp_dir().join(format!("ivtui-attach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a shot.PNG");
        std::fs::write(&file, b"\x89PNG").unwrap();
        let path = file.to_str().unwrap();
        for pasted in [
            path.to_owned(),
            format!("'{path}'"),
            format!("\"{path}\"\n"),
            path.replace(' ', "\\ "),
            format!("file://{path}"),
        ] {
            assert_eq!(
                pasted_path(&pasted).as_deref(),
                Some(file.as_path()),
                "{pasted}"
            );
        }
        assert_eq!(pasted_path("a shot.PNG"), None, "relative");
        assert_eq!(pasted_path(&format!("{path}\nmore")), None);
        assert_eq!(pasted_path(dir.join("missing.png").to_str().unwrap()), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hex_decodes() {
        assert_eq!(decode_hex("89504e47").unwrap(), b"\x89PNG");
        assert!(decode_hex("abc").is_err());
    }
}

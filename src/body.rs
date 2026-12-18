use std::cell::{Cell, OnceCell};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::gdk_pixbuf::{Colorspace, Pixbuf, PixbufLoader};
use gtk::prelude::*;
use gtk::{gio, glib};
use quick_xml::{Reader, XmlVersion, events::Event};

const MAX_IMAGES: usize = 4;
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_IMAGE_PIXELS: i64 = 16 * 1024 * 1024;
const MAX_PREVIEW_WIDTH: i32 = 200;
const MAX_PREVIEW_HEIGHT: i32 = 90;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Emphasis {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextStyle {
    pub emphasis: Emphasis,
    pub link: Option<usize>,
}

#[derive(Debug)]
pub struct Link {
    pub uri: String,
    pub label: String,
}

#[derive(Debug)]
pub enum Part {
    Text(String, TextStyle),
    Image { alt: String, preview: Rc<Preview> },
}

#[derive(Debug, Default)]
pub struct RichBody {
    pub parts: Vec<Part>,
    pub links: Vec<Link>,
}

impl RichBody {
    pub fn parse(body: String) -> (String, Option<Self>) {
        parse_markup(&body).unwrap_or((body, None))
    }

    fn push_text(&mut self, text: &str, style: TextStyle) {
        if text.is_empty() {
            return;
        }
        if let Some(link) = style.link {
            self.links[link].label.push_str(text);
        }
        if let Some(Part::Text(previous, previous_style)) = self.parts.last_mut() {
            if *previous_style == style {
                previous.push_str(text);
                return;
            }
        }
        self.parts.push(Part::Text(text.to_owned(), style));
    }
}

fn parse_markup(body: &str) -> Option<(String, Option<RichBody>)> {
    // Bodies with no XML punctuation take the existing plain-text path.
    if !body.contains(['<', '&']) {
        return None;
    }

    let mut reader = Reader::from_str(body);
    let mut text = String::new();
    let mut rich = RichBody::default();
    let mut style = TextStyle::default();
    let mut stack = Vec::new();
    let mut images = 0;
    let mut has_rich_content = false;
    loop {
        match reader.read_event().ok()? {
            Event::Text(run) => {
                let run = run.xml10_content().ok()?;
                text.push_str(&run);
                rich.push_text(&run, style);
            }
            Event::GeneralRef(reference) => {
                let mut encoded = [0; 4];
                let decoded = reference.decode().ok()?;
                let value = match reference.resolve_char_ref().ok()? {
                    Some(character) if character != '\0' => character.encode_utf8(&mut encoded),
                    Some(_) => return None,
                    None => quick_xml::escape::resolve_xml_entity(&decoded)?,
                };
                text.push_str(value);
                rich.push_text(value, style);
            }
            Event::Start(tag) => {
                stack.push(style);
                match tag.name().as_ref() {
                    b"b" => style.emphasis.bold = true,
                    b"i" => style.emphasis.italic = true,
                    b"u" => style.emphasis.underline = true,
                    b"a" => {
                        if let Some(href) = tag.try_get_attribute("href").ok()? {
                            let uri = href.normalized_value(XmlVersion::Implicit1_0).ok()?;
                            if style.link.is_none() && can_open_uri(&uri) {
                                style.link = Some(rich.links.len());
                                rich.links.push(Link {
                                    uri: uri.into_owned(),
                                    label: String::new(),
                                });
                            }
                        }
                    }
                    _ => return None,
                }
                has_rich_content |= style != TextStyle::default();
            }
            Event::End(_) => style = stack.pop()?,
            Event::Empty(tag) if tag.name().as_ref() == b"img" => {
                let alt = match tag.try_get_attribute("alt").ok()? {
                    Some(alt) => alt
                        .normalized_value(XmlVersion::Implicit1_0)
                        .ok()?
                        .into_owned(),
                    None => String::new(),
                };
                text.push_str(&alt);
                let path = match tag.try_get_attribute("src").ok()? {
                    Some(src) => {
                        local_image_path(&src.normalized_value(XmlVersion::Implicit1_0).ok()?)
                    }
                    None => None,
                };
                if let Some(path) = path.filter(|_| images < MAX_IMAGES) {
                    images += 1;
                    has_rich_content = true;
                    rich.parts.push(Part::Image {
                        alt,
                        preview: Rc::new(Preview::new(path)),
                    });
                } else {
                    rich.push_text(
                        &alt,
                        TextStyle {
                            link: None,
                            ..style
                        },
                    );
                }
            }
            Event::Empty(tag) if matches!(tag.name().as_ref(), b"b" | b"i" | b"u" | b"a") => {}
            Event::Eof if stack.is_empty() => {
                return Some((text, has_rich_content.then_some(rich)));
            }
            _ => return None,
        }
    }
}

fn can_open_uri(uri: &str) -> bool {
    if uri.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return false;
    }
    let Some((scheme, target)) = uri.split_once(':') else {
        return false;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => gio::NetworkAddress::parse_uri(uri, 0).is_ok(),
        "mailto" => !target.is_empty(),
        _ => false,
    }
}

pub fn local_image_path(source: &str) -> Option<PathBuf> {
    let path = if source.starts_with("file://") {
        let (path, host) = glib::filename_from_uri(source).ok()?;
        if host.is_some_and(|host| !host.is_empty() && !host.eq_ignore_ascii_case("localhost")) {
            return None;
        }
        path
    } else {
        PathBuf::from(source)
    };
    path.is_absolute().then_some(path)
}

#[derive(Debug)]
pub struct Preview {
    path: PathBuf,
    started: Cell<bool>,
    image: OnceCell<Pixbuf>,
}

impl Preview {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            started: Cell::new(false),
            image: OnceCell::new(),
        }
    }

    pub fn pixbuf(&self) -> Option<&Pixbuf> {
        self.image.get()
    }

    pub fn load(self: &Rc<Self>, ready: impl FnOnce() + 'static) {
        if self.started.replace(true) {
            return;
        }
        let path = self.path.clone();
        let preview = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            if preview.strong_count() == 0 {
                return;
            }
            let Ok(Some(decoded)) = gio::spawn_blocking(move || decode_file(&path)).await else {
                return;
            };
            if let Some(preview) = preview.upgrade() {
                let _ = preview.image.set(decoded.into_pixbuf());
                ready();
            }
        });
    }
}

fn decode_file(path: &Path) -> Option<DecodedImage> {
    decode_image(&read_image(path)?)
}

fn read_image(path: &Path) -> Option<Vec<u8>> {
    // The second check applies to the opened file in case the path changed after stat.
    if !readable_image(&fs::metadata(path).ok()?) {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !readable_image(&metadata) {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_IMAGE_BYTES).then_some(bytes)
}

fn readable_image(metadata: &fs::Metadata) -> bool {
    metadata.is_file() && (1..=MAX_IMAGE_BYTES).contains(&metadata.len())
}

struct DecodedImage {
    pixels: glib::Bytes,
    alpha: bool,
    width: i32,
    height: i32,
    rowstride: i32,
}

impl DecodedImage {
    fn into_pixbuf(self) -> Pixbuf {
        Pixbuf::from_bytes(
            &self.pixels,
            Colorspace::Rgb,
            self.alpha,
            8,
            self.width,
            self.height,
            self.rowstride,
        )
    }
}

fn decode_image(bytes: &[u8]) -> Option<DecodedImage> {
    let format = match bytes {
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, ..] => "png",
        [0xff, 0xd8, 0xff, ..] => "jpeg",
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
        ] => "webp",
        _ => return None,
    };
    let loader = PixbufLoader::with_type(format).ok()?;
    let rejected = Rc::new(Cell::new(false));
    let oversized = rejected.clone();
    loader.connect_size_prepared(move |loader, width, height| {
        if width <= 0 || height <= 0 || i64::from(width) * i64::from(height) > MAX_IMAGE_PIXELS {
            oversized.set(true);
            loader.set_size(1, 1);
        } else {
            let scale = (f64::from(MAX_PREVIEW_WIDTH) / f64::from(width))
                .min(f64::from(MAX_PREVIEW_HEIGHT) / f64::from(height))
                .min(1.0);
            loader.set_size(
                (f64::from(width) * scale).round().max(1.0) as i32,
                (f64::from(height) * scale).round().max(1.0) as i32,
            );
        }
    });
    let written = bytes
        .chunks(8192)
        .all(|chunk| loader.write(chunk).is_ok() && !rejected.get());
    let closed = loader.close().is_ok();
    if !written || !closed || rejected.get() {
        return None;
    }
    let image = loader.pixbuf()?;
    Some(DecodedImage {
        pixels: image.read_pixel_bytes(),
        alpha: image.has_alpha(),
        width: image.width(),
        height: image.height(),
        rowstride: image.rowstride(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_nested_emphasis_and_decodes_link_labels_and_image_alt_text() {
        let body = concat!(
            "<b>À <i>jour</i></b> ",
            "<a href=\"https://example.com/?a=1&amp;b=2\"><u>Open</u> report</a>\n",
            "<img src=\"file:///tmp/preview.png\" alt=\"A &amp; B\"/>",
        );
        let (plain, rich) = RichBody::parse(body.into());
        assert_eq!(plain, "À jour Open report\nA & B");
        let rich = rich.unwrap();
        assert_eq!(rich.links[0].uri, "https://example.com/?a=1&b=2");
        assert_eq!(rich.links[0].label, "Open report");
        assert!(matches!(&rich.parts[1], Part::Text(text, style)
            if text == "jour" && style.emphasis.bold && style.emphasis.italic));
        assert!(matches!(&rich.parts[3], Part::Text(text, style)
            if text == "Open" && style.emphasis.underline && style.link == Some(0)));
        assert!(matches!(rich.parts.last(), Some(Part::Image { alt, .. }) if alt == "A & B"));
    }

    #[test]
    fn keeps_unsafe_targets_as_text_and_malformed_markup_literal() {
        for uri in [
            "javascript:alert(1)",
            "file:///tmp/app.desktop",
            "https:/no-host",
            "https://exa mple.com",
        ] {
            let (plain, rich) = RichBody::parse(format!("<a href=\"{uri}\">Label</a>"));
            assert_eq!(plain, "Label");
            assert!(rich.is_none(), "accepted {uri}");
        }
        for source in [
            "https://example.com/remote.png",
            "file://host/a.png",
            "a.png",
        ] {
            let (plain, rich) = RichBody::parse(format!("<img src=\"{source}\" alt=\"Alt\"/>"));
            assert_eq!(plain, "Alt");
            assert!(rich.is_none(), "accepted {source}");
        }
        assert!(can_open_uri("mailto:hello@example.com"));
        assert_eq!(
            local_image_path("file://localhost/tmp/a%20b.png").unwrap(),
            Path::new("/tmp/a b.png")
        );
        for raw in ["<b>unfinished", "<b>invalid nesting</i>", "A < B & C"] {
            let (plain, rich) = RichBody::parse(raw.into());
            assert_eq!(plain, raw);
            assert!(rich.is_none());
        }
    }

    #[test]
    fn preview_decoder_fits_images_and_rejects_bad_data() {
        let source = Pixbuf::new(Colorspace::Rgb, false, 8, 600, 300).unwrap();
        source.fill(0x3c_76_ef_ff);
        let bytes = source.save_to_bufferv("png", &[]).unwrap();
        let image = decode_image(&bytes).unwrap().into_pixbuf();
        assert_eq!((image.width(), image.height()), (180, 90));
        assert!(decode_image(&bytes[..24]).is_none());
    }

    #[test]
    fn local_file_image_preview_parses_and_decodes_from_disk() {
        let source = Pixbuf::new(Colorspace::Rgb, true, 8, 320, 160).unwrap();
        source.fill(0x3c_76_ef_ff);
        let bytes = source.save_to_bufferv("png", &[]).unwrap();

        let (file, stream) = gio::File::new_tmp(Some("janodi-preview-XXXXXX.png")).unwrap();
        let (written, error) = stream
            .output_stream()
            .write_all(&bytes, gio::Cancellable::NONE)
            .unwrap();
        assert_eq!(written, bytes.len());
        assert!(error.is_none());
        stream.close(gio::Cancellable::NONE).unwrap();
        let uri = file.uri();
        let markup = format!("<b>Done</b> <img src=\"{uri}\" alt=\"Local shot\"/>");
        let (plain, rich) = RichBody::parse(markup);
        let rich = rich.expect("local image markup should produce a rich body");
        assert_eq!(plain, "Done Local shot");
        let preview = rich
            .parts
            .iter()
            .find_map(|part| match part {
                Part::Image { alt, preview } if alt == "Local shot" => Some(preview),
                _ => None,
            })
            .expect("parsed rich body should include local image preview");
        let decoded = decode_file(&preview.path)
            .expect("local image file should decode")
            .into_pixbuf();
        file.delete(gio::Cancellable::NONE).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (180, 90));
    }
}

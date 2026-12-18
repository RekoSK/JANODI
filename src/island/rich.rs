use std::cell::RefCell;
use std::ops::Range;

use gtk::cairo::{self, Context};
use gtk::gdk_pixbuf::Pixbuf;
use gtk::glib::translate::{FromGlibContainer, ToGlibPtr};
use gtk::pango::{
    AttrColor, AttrInt, AttrList, AttrShape, Attribute, Layout, LayoutLine, Rectangle, SCALE,
    Style, Underline, Weight, WrapMode,
};
use reko_lib::appearance::{Palette, Rgb, lerp_rgb};

use super::{
    CachedText, Rect, default_text_attrs, make_layout, paint_surface, paint_surface_smooth,
    pixbuf_surface, raster_device_scale, rasterize_layout,
};
use crate::body::{Part, RichBody, TextStyle};

#[derive(PartialEq)]
struct PaintKey {
    scale: (f64, f64),
    foreground: Rgb,
    link: Rgb,
}

pub(super) struct RichLayout {
    layout: Layout,
    link_ranges: Vec<(usize, Range<i32>)>,
    link_rects: Vec<Vec<Rect>>,
    images: Vec<(Pixbuf, f64, f64)>,
    cached: RefCell<Option<(PaintKey, CachedText)>>,
}

impl RichLayout {
    pub(super) fn new(cr: &Context, font: &str, body: &RichBody, width: i32) -> Self {
        let mut text = String::new();
        let mut styles = Vec::new();
        let mut images = Vec::new();
        for part in &body.parts {
            let start = text.len();
            match part {
                Part::Text(run, style) => {
                    text.push_str(run);
                    if *style != TextStyle::default() {
                        styles.push((start..text.len(), *style));
                    }
                }
                Part::Image { alt, preview } => {
                    if let Some(pixbuf) = preview.pixbuf() {
                        text.push('\u{fffc}');
                        images.push((start..text.len(), pixbuf.clone()));
                    } else {
                        text.push_str(alt);
                    }
                }
            }
        }

        let trimmed = text.trim();
        let start = text.len() - text.trim_start().len();
        let end = start + trimmed.len();
        let attrs = default_text_attrs();
        let mut link_ranges = Vec::new();
        for (range, style) in styles {
            let from = range.start.max(start);
            let to = range.end.min(end);
            if from >= to {
                continue;
            }
            let range = (from - start) as i32..(to - start) as i32;
            if style.emphasis.bold {
                insert(&attrs, AttrInt::new_weight(Weight::Bold), &range);
            }
            if style.emphasis.italic {
                insert(&attrs, AttrInt::new_style(Style::Italic), &range);
            }
            if style.emphasis.underline || style.link.is_some() {
                insert(&attrs, AttrInt::new_underline(Underline::Single), &range);
            }
            if let Some(link) = style.link {
                link_ranges.push((link, range));
            }
        }
        for (range, pixbuf) in &images {
            let height = pixbuf.height() * SCALE;
            let shape = Rectangle::new(0, -height, pixbuf.width() * SCALE, height);
            let range = (range.start - start) as i32..(range.end - start) as i32;
            insert(&attrs, AttrShape::new(&shape, &shape), &range);
        }
        let layout = make_layout(cr, font, 13.0, Weight::Medium, trimmed);
        layout.set_width(width * SCALE);
        layout.set_wrap(WrapMode::WordChar);
        layout.set_attributes(Some(&attrs));

        let metrics = layout
            .context()
            .metrics(layout.font_description().as_ref(), None);
        let mut lines = Vec::new();
        let mut iter = layout.iter();
        while let Some(line) = iter.line_readonly() {
            let baseline = iter.baseline();
            let (top, bottom) = iter.line_yrange();
            lines.push((
                line,
                baseline,
                top.max(baseline - metrics.ascent()),
                bottom.min(baseline + metrics.descent()),
            ));
            if !iter.next_line() {
                break;
            }
        }

        let mut link_rects = vec![Vec::new(); body.links.len()];
        for (link, range) in &link_ranges {
            let (first, _) = layout.index_to_line_x(range.start, false);
            let (last, _) = layout.index_to_line_x(range.end, false);
            let Some(link_lines) = lines.get(first as usize..=last as usize) else {
                continue;
            };
            for (line, _, top, bottom) in link_lines {
                let from = line.start_index().max(range.start);
                let to = (line.start_index() + line.length()).min(range.end);
                if from >= to {
                    continue;
                }
                for pair in line_x_ranges(line, from, to).chunks_exact(2) {
                    link_rects[*link].push(Rect {
                        x: pixels(pair[0]),
                        y: pixels(*top),
                        w: pixels(pair[1] - pair[0]),
                        h: pixels(bottom - top),
                    });
                }
            }
        }

        let images = images
            .into_iter()
            .filter_map(|(range, pixbuf)| {
                let index = (range.start - start) as i32;
                let (line, _) = layout.index_to_line_x(index, false);
                let pos = layout.index_to_pos(index);
                let x = pixels(pos.x() + pos.width().min(0));
                let y = pixels(lines.get(line as usize)?.1) - f64::from(pixbuf.height());
                Some((pixbuf, x, y))
            })
            .collect();
        Self {
            layout,
            link_ranges,
            link_rects,
            images,
            cached: RefCell::new(None),
        }
    }

    pub(super) fn height(&self) -> f64 {
        f64::from(self.layout.pixel_size().1.max(17))
    }

    pub(super) fn links(&self) -> impl Iterator<Item = (usize, &[Rect])> {
        self.link_rects
            .iter()
            .enumerate()
            .filter_map(|(index, rects)| (!rects.is_empty()).then_some((index, rects.as_slice())))
    }

    pub(super) fn link_rects(&self, index: usize) -> &[Rect] {
        self.link_rects.get(index).map_or(&[], Vec::as_slice)
    }

    pub(super) fn paint(
        &self,
        cr: &Context,
        x: f64,
        y: f64,
        opacity: f64,
        smooth: bool,
        palette: &Palette,
        high_contrast: bool,
    ) -> Result<(), cairo::Error> {
        let paint = if smooth {
            paint_surface_smooth
        } else {
            paint_surface
        };
        let foreground = palette.text_capsule;
        let key = PaintKey {
            scale: raster_device_scale(cr),
            foreground,
            link: if high_contrast {
                palette.text_primary
            } else {
                lerp_rgb(foreground, palette.accent_action, 0.4)
            },
        };
        let mut cached = self.cached.borrow_mut();
        if !cached
            .as_ref()
            .is_some_and(|(previous, _)| *previous == key)
        {
            let layout = self.layout.copy();
            if let Some(attrs) = layout.attributes().and_then(|attrs| attrs.copy()) {
                let (r, g, b) = key.link;
                let channel = |value: f64| (value.clamp(0.0, 1.0) * f64::from(u16::MAX)) as u16;
                for (_, range) in &self.link_ranges {
                    insert(
                        &attrs,
                        AttrColor::new_foreground(channel(r), channel(g), channel(b)),
                        range,
                    );
                }
                layout.set_attributes(Some(&attrs));
            }
            let text = rasterize_layout(&layout, key.scale, foreground, palette.text_shadow, 0.0)?;
            *cached = text.map(|text| (key, text));
        }
        if let Some((_, text)) = &*cached {
            paint(
                cr,
                &text.surface,
                x + text.origin_x,
                y + text.origin_y,
                opacity,
            )?;
        }
        for (pixbuf, image_x, image_y) in &self.images {
            let surface = pixbuf_surface(pixbuf)?;
            paint(cr, &surface, x + image_x, y + image_y, opacity)?;
        }
        Ok(())
    }
}

fn pixels(units: i32) -> f64 {
    f64::from(units) / f64::from(SCALE)
}

fn line_x_ranges(line: &LayoutLine, from: i32, to: i32) -> Vec<i32> {
    let mut coordinates = std::ptr::null_mut();
    let mut count = 0;
    // Pango returns two integers per range in a caller-owned GLib allocation.
    // The pango 0.18 wrapper transfers only the first integer per range.
    // SAFETY: `line` holds a live `PangoLayoutLine*` for this call, and Pango writes
    // `count * 2` caller-owned `c_int` endpoints into `coordinates`, transferred via `from_glib_full_num`.
    unsafe {
        gtk::pango::ffi::pango_layout_line_get_x_ranges(
            line.to_glib_none().0,
            from,
            to,
            &mut coordinates,
            &mut count,
        );
        FromGlibContainer::from_glib_full_num(coordinates, count as usize * 2)
    }
}

fn insert(attrs: &AttrList, attr: impl Into<Attribute>, range: &Range<i32>) {
    let mut attr = attr.into();
    attr.set_start_index(range.start as u32);
    attr.set_end_index(range.end as u32);
    attrs.insert(attr);
}

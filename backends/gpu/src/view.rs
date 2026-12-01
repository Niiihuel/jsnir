//! Turns the host's drawing items into GPU draws, packing text and icon bitmaps into the
//! renderer's persistent texture atlas and caching them between frames without O(N²) eviction.
use crate::renderer::{AtlasAlloc, Color, Draw, Image, Renderer, ShaderDraw};
use jsnir::{
    editor::EditorBitmapKey,
    host::{CellFlags, Corners, GridCell, Host, ImageData, Item, Rect},
    icons,
    text::{TextBitmap, TextStyle, node_spans},
    tree::{Icon, Span, TextAlign},
};
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
};

// Exact value key for rich-text spans comparing floats by their bits, avoiding `format!("{spans:?}")`.
#[derive(Clone)]
struct SpanList(Vec<Span>);

impl PartialEq for SpanList {
    fn eq(&self, other: &Self) -> bool {
        if self.0.len() != other.0.len() {
            return false;
        }
        self.0.iter().zip(&other.0).all(|(a, b)| {
            a.text == b.text
                && a.color == b.color
                && a.weight == b.weight
                && a.size.map(f32::to_bits) == b.size.map(f32::to_bits)
                && a.family == b.family
                && a.underline == b.underline
                && a.italic == b.italic
                && a.strike == b.strike
                && a.background == b.background
                && a.background_radius.to_bits() == b.background_radius.to_bits()
                && match (&a.image, &b.image) {
                    (None, None) => true,
                    (Some(x), Some(y)) => {
                        x.source == y.source
                            && x.width.to_bits() == y.width.to_bits()
                            && x.height.to_bits() == y.height.to_bits()
                    }
                    _ => false,
                }
        })
    }
}

impl Eq for SpanList {}

impl Hash for SpanList {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.len().hash(state);
        for s in &self.0 {
            s.text.hash(state);
            s.color.hash(state);
            s.weight.hash(state);
            s.size.map(f32::to_bits).hash(state);
            s.family.hash(state);
            s.underline.hash(state);
            s.italic.hash(state);
            s.strike.hash(state);
            s.background.hash(state);
            s.background_radius.to_bits().hash(state);
            if let Some(img) = &s.image {
                true.hash(state);
                img.source.hash(state);
                img.width.to_bits().hash(state);
                img.height.to_bits().hash(state);
            } else {
                false.hash(state);
            }
        }
    }
}

// Bitmaps depend on everything that changes their pixels; floats are compared by their bits.
#[derive(PartialEq, Eq, Hash)]
struct TextKey {
    text: String,
    spans: Option<SpanList>,
    size: [u32; 2],
    scale: u32,
    wrap: bool,
    style: [u32; 4],
    color: [u8; 4],
    family: Option<String>,
    align: TextAlign,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct IconKey {
    icon: Icon,
    size: u32,
    scale: u32,
    stroke: u32,
    draw: u32,
    color: [u8; 4],
}

struct CacheEntry {
    image: Image,
    last_used: u64,
    // `Some(epoch)` while packed in the renderer's texture atlas; `None` for standalone GPU textures.
    atlas_epoch: Option<u64>,
}

// The texture of a dynamic image, kept while frames draw it, and the update (`seq`) it shows.
struct DynamicEntry {
    texture: wgpu::Texture,
    image: Image,
    last_used: u64,
    seq: u64,
}

// What a `TextGrid` cell's glyphs and rows were lowered with, in exact bits. `pixels` is `scale * zoom`.
#[derive(Clone, PartialEq, Eq, Hash)]
struct GridStyle {
    cell: [u32; 2],
    pixels: u32,
    size: u32,
    weight: u16,
    family: Option<String>,
}

// One glyph bitmap: the cell's text in `style`, bold and italic as flagged, `wide` when it spans two cells.
#[derive(PartialEq, Eq, Hash)]
struct GlyphKey {
    text: String,
    wide: bool,
    bold: bool,
    italic: bool,
    style: GridStyle,
}

struct GlyphEntry {
    entry: CacheEntry,
    // A color glyph (emoji) keeps its own colors; a mask is white with alpha and takes the cell's color.
    colored: bool,
}

// Logical pixels from the top-left corner of a row, which is the grid's origin plus `row * cell height`.
enum RowPiece {
    Fill {
        rect: Rect,
        color: Color,
    },
    Glyph {
        at: [f32; 2],
        image: Image,
        colored: bool,
        color: Color,
        dim: bool,
    },
}

// A lowered row, kept while its row version, columns, font and atlas epoch stay the same.
struct RowEntry {
    cols: u16,
    epoch: u64,
    style: GridStyle,
    pieces: Vec<RowPiece>,
    last_used: u64,
}

// Where a `TextGrid` item sits and how it is scaled and clipped this frame.
struct GridPlace {
    origin: [f32; 2],
    zoom: f32,
    // `zoom` over the quantized zoom the glyphs were rasterized at.
    resample: f32,
    stretch: [f32; 2],
    stretched: bool,
    scale: f32,
    clip: Rect,
    round_clip: Option<(Rect, Corners)>,
    opacity: f32,
    brightness: f32,
}

#[derive(Default)]
pub struct View {
    texts: HashMap<TextKey, CacheEntry>,
    icons: HashMap<IconKey, CacheEntry>,
    // App images and masks keyed directly by their generation (`(image, last_used_frame)`).
    images: HashMap<u64, (Image, u64)>,
    // Dynamic images, keyed by their generation (the texture's identity).
    dynamic: HashMap<u64, DynamicEntry>,
    // The focused field's text bitmap and the key it was made for; no image while the field is empty.
    editor: Option<(EditorBitmapKey, Option<Image>)>,
    glyphs: HashMap<GlyphKey, GlyphEntry>,
    // Lowered rows of every `TextGrid`, keyed by their row version (unique within a host).
    grid_rows: HashMap<u64, RowEntry>,
    // The host's font epoch when the bitmaps were made.
    font_epoch: u64,
    atlas_epoch: u64,
    atlas_needs_clear: bool,
    standalone_count: usize,
    frame_id: u64,
    #[cfg(test)]
    glyph_rasters: usize,
    #[cfg(test)]
    rows_lowered: usize,
    #[cfg(test)]
    text_rasters: usize,
}

fn style_bits(style: &TextStyle) -> [u32; 4] {
    [
        style.size.to_bits(),
        style.line_height.to_bits(),
        u32::from(style.weight),
        style.letter_spacing.to_bits(),
    ]
}

impl View {
    /// Forgets every cached image, for a new GPU device.
    pub fn reset(&mut self) {
        self.texts.clear();
        self.icons.clear();
        self.images.clear();
        self.dynamic.clear();
        self.glyphs.clear();
        self.grid_rows.clear();
        self.editor = None;
        self.atlas_epoch = 0;
        self.atlas_needs_clear = false;
        self.standalone_count = 0;
    }

    // The GPU image of an app image, uploaded the first time a frame uses its generation.
    fn image(&mut self, renderer: &Renderer, image: &ImageData) -> Image {
        if image.is_dynamic() {
            return self.dynamic_image(renderer, image);
        }
        let frame_id = self.frame_id;
        if let Some((cached, last_used)) = self.images.get_mut(&image.generation) {
            *last_used = frame_id;
            return cached.clone();
        }
        let size = image.size.map(|side| side as usize);
        let uploaded = renderer.rgba_image(&image.rgba, size);
        self.images
            .insert(image.generation, (uploaded.clone(), frame_id));
        uploaded
    }

    // A dynamic image's texture, made the first time a frame draws its generation, then caught up to the image's `seq`.
    // A view that applied an update older than `base_seq` cannot replay the rectangles and writes the whole image;
    // any other view writes the rectangles it is missing, from the image's pixels at its `seq`.
    fn dynamic_image(&mut self, renderer: &Renderer, image: &ImageData) -> Image {
        let frame_id = self.frame_id;
        let [w, h] = image.size;
        if !self.dynamic.contains_key(&image.generation) {
            let (texture, made) = renderer.dynamic_image(image.size, image.format);
            renderer.write_dynamic(&texture, [0, 0, w, h], &image.rgba);
            self.dynamic.insert(
                image.generation,
                DynamicEntry {
                    texture,
                    image: made,
                    last_used: frame_id,
                    seq: image.seq,
                },
            );
        }
        let entry = self
            .dynamic
            .get_mut(&image.generation)
            .expect("inserted above");
        entry.last_used = frame_id;
        if image.seq > entry.seq {
            if entry.seq >= image.base_seq {
                for region in image.regions.iter().filter(|r| r.seq > entry.seq) {
                    let pixels = image.region_pixels(region.rect);
                    renderer.write_dynamic(&entry.texture, region.rect, &pixels);
                }
            } else {
                renderer.write_dynamic(&entry.texture, [0, 0, w, h], &image.rgba);
            }
            entry.seq = image.seq;
        }
        entry.image.clone()
    }

    fn mask(&mut self, renderer: &Renderer, mask: Option<(ImageData, Rect)>) -> Option<(Image, Rect)> {
        mask.map(|(image, rect)| (self.image(renderer, &image), rect))
    }

    fn upload_tile(&mut self, renderer: &mut Renderer, bitmap: TextBitmap) -> CacheEntry {
        match renderer.atlas_image(&bitmap) {
            AtlasAlloc::Packed(image) => CacheEntry {
                image,
                last_used: self.frame_id,
                atlas_epoch: Some(renderer.atlas_epoch()),
            },
            AtlasAlloc::Full => {
                // Keep previously emitted draws in this frame intact; reset the atlas at the start of the next frame.
                self.atlas_needs_clear = true;
                self.standalone_count += 1;
                CacheEntry {
                    image: renderer.image(bitmap),
                    last_used: self.frame_id,
                    atlas_epoch: None,
                }
            }
            AtlasAlloc::Oversized => {
                self.standalone_count += 1;
                CacheEntry {
                    image: renderer.image(bitmap),
                    last_used: self.frame_id,
                    atlas_epoch: None,
                }
            }
        }
    }

    // The glyph bitmap of one grid cell (or two, when wide), rasterized once per key with the text engine.
    fn glyph(
        &mut self,
        host: &mut Host,
        renderer: &mut Renderer,
        key: GlyphKey,
        max_side: usize,
    ) -> Option<(Image, bool)> {
        if let Some(glyph) = self.glyphs.get_mut(&key) {
            glyph.entry.last_used = self.frame_id;
            return Some((glyph.entry.image.clone(), glyph.colored));
        }
        #[cfg(test)]
        {
            self.glyph_rasters += 1;
        }
        let [cw, ch] = key.style.cell.map(f32::from_bits);
        let style = TextStyle {
            size: f32::from_bits(key.style.size),
            line_height: ch,
            weight: key.style.weight,
            letter_spacing: 0.,
            color: [255; 4],
            family: key.style.family.clone(),
            align: TextAlign::Start,
        };
        let span = Span {
            text: key.text.clone(),
            weight: key.bold.then_some(700),
            italic: key.italic,
            ..Span::default()
        };
        let width = if key.wide { 2. * cw } else { cw };
        let bitmap = host.raster_text(
            &[span],
            [width, ch],
            f32::from_bits(key.style.pixels),
            false,
            max_side,
            style,
        )?;
        // A white mask has red, green and blue equal to its alpha, premultiplied; anything else is a color glyph.
        let colored = bitmap
            .rgba
            .chunks_exact(4)
            .any(|px| px[0] != px[3] || px[1] != px[3] || px[2] != px[3]);
        let entry = self.upload_tile(renderer, bitmap);
        let image = entry.image.clone();
        self.glyphs.insert(key, GlyphEntry { entry, colored });
        Some((image, colored))
    }

    // Lowers one row of cells into pieces relative to the row's top-left corner. Cells past `cols` are not drawn.
    #[allow(clippy::too_many_arguments)]
    fn lower_row(
        &mut self,
        host: &mut Host,
        renderer: &mut Renderer,
        cells: &[GridCell],
        cols: u16,
        cell: [f32; 2],
        style: &GridStyle,
        max_side: usize,
    ) -> Vec<RowPiece> {
        let [cw, ch] = cell;
        let cells = &cells[..cells.len().min(cols as usize)];
        let mut pieces = Vec::new();
        // The background of a wide cell's spacer is the wide cell's own: the spacer draws nothing.
        let background = |i: usize| {
            let cell = &cells[i];
            if cell.flags.contains(CellFlags::WIDE_SPACER) && i > 0 {
                cells[i - 1].bg
            } else {
                cell.bg
            }
        };
        let mut i = 0;
        while i < cells.len() {
            let Some(bg) = background(i) else {
                i += 1;
                continue;
            };
            let start = i;
            while i < cells.len() && background(i) == Some(bg) {
                i += 1;
            }
            pieces.push(RowPiece::Fill {
                rect: [start as f32 * cw, 0., (i - start) as f32 * cw, ch],
                color: bg,
            });
        }
        for (index, data) in cells.iter().enumerate() {
            if data.flags.contains(CellFlags::WIDE_SPACER) {
                continue;
            }
            let wide = data.flags.contains(CellFlags::WIDE);
            let span = if wide { 2. } else { 1. };
            let x = index as f32 * cw;
            if data.text.chars().any(|c| !c.is_whitespace()) {
                let key = GlyphKey {
                    text: data.text.clone(),
                    wide,
                    bold: data.flags.contains(CellFlags::BOLD),
                    italic: data.flags.contains(CellFlags::ITALIC),
                    style: style.clone(),
                };
                if let Some((image, colored)) = self.glyph(host, renderer, key, max_side) {
                    pieces.push(RowPiece::Glyph {
                        at: [x, 0.],
                        image,
                        colored,
                        color: data.fg,
                        dim: data.flags.contains(CellFlags::DIM),
                    });
                }
            }
            if data.flags.contains(CellFlags::UNDERLINE) {
                pieces.push(RowPiece::Fill {
                    rect: [x, ch - 1., span * cw, 1.],
                    color: data.underline.unwrap_or(data.fg),
                });
            }
            if data.flags.contains(CellFlags::STRIKE) {
                pieces.push(RowPiece::Fill {
                    rect: [x, (ch * 0.5).floor(), span * cw, 1.],
                    color: data.fg,
                });
            }
        }
        pieces
    }

    pub fn draws(
        &mut self,
        host: &mut Host,
        renderer: &mut Renderer,
        items: Vec<Item>,
        scale: f32,
    ) -> Vec<Draw> {
        let max_side = renderer.device.limits().max_texture_dimension_2d as usize;
        self.frame_id = self.frame_id.wrapping_add(1).max(1);
        let frame_id = self.frame_id;

        if self.font_epoch != host.font_epoch() {
            // The fonts changed: every bitmap of text, and the focused field's, was made with the old ones.
            self.texts.clear();
            self.icons.clear();
            self.glyphs.clear();
            self.grid_rows.clear();
            self.editor = None;
            renderer.clear_atlas();
            self.atlas_epoch = renderer.atlas_epoch();
            self.atlas_needs_clear = false;
            self.standalone_count = 0;
            self.font_epoch = host.font_epoch();
        } else if self.atlas_needs_clear {
            renderer.clear_atlas();
            self.texts.retain(|_, e| e.atlas_epoch.is_none());
            self.icons.retain(|_, e| e.atlas_epoch.is_none());
            self.glyphs.retain(|_, e| e.entry.atlas_epoch.is_none());
            self.atlas_epoch = renderer.atlas_epoch();
            self.atlas_needs_clear = false;
        } else if self.atlas_epoch != renderer.atlas_epoch() {
            let epoch = renderer.atlas_epoch();
            self.texts
                .retain(|_, e| e.atlas_epoch.is_none_or(|ep| ep == epoch));
            self.icons
                .retain(|_, e| e.atlas_epoch.is_none_or(|ep| ep == epoch));
            self.glyphs
                .retain(|_, e| e.entry.atlas_epoch.is_none_or(|ep| ep == epoch));
            self.atlas_epoch = epoch;
        }

        let mut draws = Vec::with_capacity(items.len());
        let mut skip_surface_depth = 0usize;
        for item in items {
            if skip_surface_depth > 0 {
                match item {
                    Item::PushSurface { .. } => skip_surface_depth += 1,
                    Item::PopSurface => {
                        skip_surface_depth -= 1;
                        if skip_surface_depth == 0 {
                            draws.push(Draw::PopSurface);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            match item {
                Item::PushLayer { opacity } => draws.push(Draw::PushLayer { opacity }),
                Item::PopLayer => draws.push(Draw::PopLayer),
                Item::PushSurface {
                    source,
                    dest,
                    radius,
                    opacity,
                    clip,
                    round_clip,
                    additive,
                    cache_key,
                } => {
                    let cached = cache_key.is_some_and(|key| {
                        let surf_px = [
                            (source[2] * scale).ceil().max(1.) as u32,
                            (source[3] * scale).ceil().max(1.) as u32,
                        ];
                        renderer.has_cached_surface(key, surf_px)
                    });
                    draws.push(Draw::PushSurface {
                        source,
                        dest,
                        radius,
                        opacity,
                        clip,
                        round_clip,
                        additive,
                        cache_key,
                    });
                    if cached {
                        skip_surface_depth = 1;
                    }
                }
                Item::PopSurface => draws.push(Draw::PopSurface),
                Item::Backdrop {
                    rect,
                    radius,
                    blur,
                    saturation,
                    opacity,
                    clip,
                    round_clip,
                } => draws.push(Draw::Backdrop {
                    rect,
                    radius,
                    blur,
                    saturation,
                    opacity,
                    clip,
                    round_clip,
                }),
                Item::Shadow {
                    rect,
                    radius,
                    shadow,
                    clip,
                    round_clip,
                } => {
                    draws.push(
                        Draw::shadow(
                            rect,
                            radius,
                            shadow.y,
                            shadow.blur,
                            shadow.spread,
                            shadow.color,
                            clip,
                        )
                        .rounded_clip(round_clip),
                    );
                }
                Item::Fill {
                    rect,
                    radius,
                    top,
                    bottom,
                    clip,
                    round_clip,
                    mask,
                } => {
                    let mask = self.mask(renderer, mask);
                    draws.push(
                        Draw::gradient(rect, clip, radius, top, bottom)
                            .rounded_clip(round_clip)
                            .masked(mask),
                    );
                }
                Item::Shader {
                    rect,
                    radius,
                    shader,
                    time,
                    pointer,
                    params,
                    colors,
                    texture,
                    clip,
                    round_clip,
                    mask,
                } => {
                    let texture = texture.as_ref().map(|img| self.image(renderer, img));
                    let mask = self.mask(renderer, mask);
                    draws.push(Draw::Shader(Box::new(ShaderDraw {
                        rect,
                        clip,
                        round_clip,
                        radius,
                        wgsl: shader.wgsl,
                        generation: shader.generation,
                        time,
                        pointer,
                        params,
                        colors,
                        texture,
                        mask,
                    })));
                }
                Item::Inset {
                    rect,
                    radius,
                    spread,
                    offset,
                    color,
                    clip,
                    round_clip,
                    mask,
                } => {
                    let mask = self.mask(renderer, mask);
                    draws.push(
                        Draw::inset(rect, clip, radius, spread, offset, color)
                            .rounded_clip(round_clip)
                            .masked(mask),
                    );
                }
                Item::Text {
                    rect,
                    text,
                    spans,
                    mut style,
                    wrap,
                    zoom,
                    stretch,
                    clip,
                    round_clip,
                } => {
                    // Rasterized at its logical size and a quantized zoom (`raster_zoom`), then stretched on GPU by
                    // `zoom / raster` and by `stretch` when `kx != ky`.
                    let raster = raster_zoom(zoom);
                    let resample = zoom / raster;
                    let stretched = raster != zoom
                        || (stretch[0] - 1.).abs() > 1e-4
                        || (stretch[1] - 1.).abs() > 1e-4;
                    let mut size = [rect[2] / (zoom * stretch[0]), rect[3] / (zoom * stretch[1])];
                    // `rect / zoom` drifts by an ULP per animated frame; a resampled bitmap does not need those bits.
                    if raster != zoom {
                        size = size.map(|side| (side * 64.).round() / 64.);
                    }
                    let pixels = scale * raster;
                    let key = TextKey {
                        text,
                        spans: spans.map(SpanList),
                        size: size.map(f32::to_bits),
                        scale: pixels.to_bits(),
                        wrap,
                        style: style_bits(&style),
                        color: style.color,
                        family: style.family.take(),
                        align: style.align,
                    };
                    let push_text = |draws: &mut Vec<Draw>, img: &Image| {
                        if stretched {
                            let dst = [
                                rect[0],
                                rect[1],
                                (img.size[0] as f32 / scale) * resample * stretch[0],
                                (img.size[1] as f32 / scale) * resample * stretch[1],
                            ];
                            draws.push(
                                Draw::image_in(img, dst, [0.; 4], clip, [255; 4])
                                    .rounded_clip(round_clip),
                            );
                        } else {
                            draws.push(
                                Draw::image(img, snap([rect[0], rect[1]], scale), scale, clip)
                                    .rounded_clip(round_clip),
                            );
                        }
                    };
                    if let Some(entry) = self.texts.get_mut(&key) {
                        entry.last_used = frame_id;
                        push_text(&mut draws, &entry.image);
                    } else {
                        #[cfg(test)]
                        {
                            self.text_rasters += 1;
                        }
                        style.family = key.family.clone();
                        let runs = node_spans(
                            &key.text,
                            key.spans.as_ref().map(|spans| spans.0.as_slice()),
                        );
                        let Some(bitmap) =
                            host.raster_text(&runs, size, pixels, wrap, max_side, style)
                        else {
                            continue;
                        };
                        let entry = self.upload_tile(renderer, bitmap);
                        push_text(&mut draws, &entry.image);
                        self.texts.insert(key, entry);
                    }
                }
                Item::Icon {
                    rect,
                    icon,
                    stroke,
                    draw,
                    color,
                    zoom: _,
                    stretch,
                    clip,
                    round_clip,
                } => {
                    let stretched =
                        (stretch[0] - 1.).abs() > 1e-4 || (stretch[1] - 1.).abs() > 1e-4;
                    let base_size = if stretch[0] > 1e-4 {
                        rect[2] / stretch[0]
                    } else {
                        rect[2]
                    };
                    let key = IconKey {
                        icon,
                        size: base_size.to_bits(),
                        scale: scale.to_bits(),
                        stroke: stroke.to_bits(),
                        draw: draw.to_bits(),
                        color,
                    };
                    let push_icon = |draws: &mut Vec<Draw>, img: &Image| {
                        if stretched {
                            draws.push(
                                Draw::image_in(img, rect, [0.; 4], clip, [255; 4])
                                    .rounded_clip(round_clip),
                            );
                        } else {
                            draws.push(
                                Draw::image(img, snap([rect[0], rect[1]], scale), scale, clip)
                                    .rounded_clip(round_clip),
                            );
                        }
                    };
                    if let Some(entry) = self.icons.get_mut(&key) {
                        entry.last_used = frame_id;
                        push_icon(&mut draws, &entry.image);
                    } else {
                        let Some(bitmap) =
                            icons::rasterize(icon, base_size, stroke, draw, color, scale)
                        else {
                            continue;
                        };
                        let entry = self.upload_tile(renderer, bitmap);
                        push_icon(&mut draws, &entry.image);
                        self.icons.insert(key, entry);
                    }
                }
                Item::Image {
                    rect,
                    radius,
                    image,
                    tint,
                    clip,
                    round_clip,
                    mask,
                } => {
                    let texture = self.image(renderer, &image);
                    // The mask is snapped with the image, so it keeps the same pixels as the image it masks.
                    let fitted = one_to_one(rect, image.size, scale);
                    let mask = mask.map(|(pixels, mask_rect)| {
                        let mask_rect = if fitted.is_some() {
                            snap_rect(mask_rect, scale)
                        } else {
                            mask_rect
                        };
                        (pixels, mask_rect)
                    });
                    let mask = self.mask(renderer, mask);
                    draws.push(
                        Draw::image_in(&texture, fitted.unwrap_or(rect), radius, clip, tint)
                            .rounded_clip(round_clip)
                            .masked(mask),
                    );
                }
                Item::Grid {
                    rect,
                    cell,
                    font,
                    zoom,
                    stretch,
                    opacity,
                    brightness,
                    clip,
                    round_clip,
                    grid,
                } => {
                    let raster = raster_zoom(zoom);
                    let style = GridStyle {
                        cell: cell.map(f32::to_bits),
                        pixels: (scale * raster).to_bits(),
                        size: font.size.to_bits(),
                        weight: font.weight,
                        family: font.family.clone(),
                    };
                    let place = GridPlace {
                        origin: [rect[0], rect[1]],
                        zoom,
                        resample: zoom / raster,
                        stretch,
                        stretched: raster != zoom
                            || (stretch[0] - 1.).abs() > 1e-4
                            || (stretch[1] - 1.).abs() > 1e-4,
                        scale,
                        clip,
                        round_clip,
                        opacity,
                        brightness,
                    };
                    let epoch = renderer.atlas_epoch();
                    for (index, row) in grid.rows_data.iter().enumerate() {
                        let cached = self.grid_rows.get(&row.version).is_some_and(|e| {
                            e.cols == grid.cols && e.epoch == epoch && e.style == style
                        });
                        if !cached {
                            let pieces = self.lower_row(
                                host, renderer, &row.cells, grid.cols, cell, &style, max_side,
                            );
                            self.grid_rows.insert(
                                row.version,
                                RowEntry {
                                    cols: grid.cols,
                                    epoch,
                                    style: style.clone(),
                                    pieces,
                                    last_used: frame_id,
                                },
                            );
                            #[cfg(test)]
                            {
                                self.rows_lowered += 1;
                            }
                        }
                        let entry = self.grid_rows.get_mut(&row.version).expect("lowered above");
                        entry.last_used = frame_id;
                        place.push(&mut draws, &entry.pieces, index as f32 * cell[1]);
                    }
                }
                Item::Editor {
                    rect,
                    frame,
                    caret,
                    selection,
                    caret_color,
                    stretch,
                    clip,
                    round_clip,
                } => {
                    let stretched =
                        (stretch[0] - 1.).abs() > 1e-4 || (stretch[1] - 1.).abs() > 1e-4;
                    for [x, y, w, h] in &frame.selection {
                        draws.push(
                            Draw::fill(
                                [
                                    rect[0] + x * stretch[0],
                                    rect[1] + y * stretch[1],
                                    *w * stretch[0],
                                    *h * stretch[1],
                                ],
                                clip,
                                selection,
                            )
                            .rounded_clip(round_clip),
                        );
                    }
                    let key = frame.bitmap_key;
                    match frame.bitmap {
                        Some(bitmap) => self.editor = Some((key, Some(renderer.image(bitmap)))),
                        None if self.editor.as_ref().is_none_or(|(old, _)| *old != key) => {
                            self.editor = Some((key, None))
                        }
                        None => {}
                    }
                    if let Some((_, Some(image))) = &self.editor {
                        if stretched {
                            let dst = [
                                rect[0],
                                rect[1],
                                (image.size[0] as f32 / scale) * stretch[0],
                                (image.size[1] as f32 / scale) * stretch[1],
                            ];
                            draws.push(
                                Draw::image_in(image, dst, [0.; 4], clip, [255; 4])
                                    .rounded_clip(round_clip),
                            );
                        } else {
                            draws.push(
                                Draw::image(image, snap([rect[0], rect[1]], scale), scale, clip)
                                    .rounded_clip(round_clip),
                            );
                        }
                    }
                    for [x, y, w, h] in &frame.composition {
                        draws.push(
                            Draw::fill(
                                [
                                    rect[0] + x * stretch[0],
                                    rect[1] + y * stretch[1],
                                    *w * stretch[0],
                                    *h * stretch[1],
                                ],
                                clip,
                                caret_color,
                            )
                            .rounded_clip(round_clip),
                        );
                    }
                    if let Some(caret) = caret {
                        draws.push(Draw::fill(caret, clip, caret_color).rounded_clip(round_clip));
                    }
                }
            }
        }

        // O(1) steady-state cleanup: atlas tiles stay cached inside the bounded persistent atlas
        // (avoiding re-rasterization on scroll-back); standalone textures are reclaimed immediately.
        if !self.images.is_empty() {
            self.images.retain(|_, (_, last)| *last == frame_id);
        }
        // A dynamic image not drawn this frame loses its texture; the host then sends it whole when it returns.
        self.dynamic.retain(|_, entry| entry.last_used == frame_id);
        self.grid_rows
            .retain(|_, entry| entry.last_used == frame_id);
        if self.standalone_count > 0 {
            let mut standalone = 0usize;
            self.texts.retain(|_, e| {
                let keep = e.atlas_epoch.is_some() || e.last_used == frame_id;
                if keep && e.atlas_epoch.is_none() {
                    standalone += 1;
                }
                keep
            });
            self.icons.retain(|_, e| {
                let keep = e.atlas_epoch.is_some() || e.last_used == frame_id;
                if keep && e.atlas_epoch.is_none() {
                    standalone += 1;
                }
                keep
            });
            self.glyphs.retain(|_, e| {
                let entry = &e.entry;
                let keep = entry.atlas_epoch.is_some() || entry.last_used == frame_id;
                if keep && entry.atlas_epoch.is_none() {
                    standalone += 1;
                }
                keep
            });
            self.standalone_count = standalone;
        }
        draws
    }
}

impl GridPlace {
    // `color` with its channels scaled by brightness and its alpha by opacity and `alpha`, straight as the renderer takes it.
    fn color(&self, color: Color, alpha: f32) -> Color {
        let lit = |c: u8| (f32::from(c) * self.brightness).round().clamp(0., 255.) as u8;
        let a = (f32::from(color[3]) * self.opacity * alpha)
            .round()
            .clamp(0., 255.) as u8;
        [lit(color[0]), lit(color[1]), lit(color[2]), a]
    }

    // Emits the pieces of one row, which starts `row_y` logical pixels below the grid's origin.
    fn push(&self, draws: &mut Vec<Draw>, pieces: &[RowPiece], row_y: f32) {
        let [zx, zy] = [self.zoom * self.stretch[0], self.zoom * self.stretch[1]];
        for piece in pieces {
            match piece {
                RowPiece::Fill {
                    rect: [x, y, w, h],
                    color,
                } => {
                    let rect = [
                        self.origin[0] + x * zx,
                        self.origin[1] + (y + row_y) * zy,
                        w * zx,
                        h * zy,
                    ];
                    draws.push(
                        Draw::fill(rect, self.clip, self.color(*color, 1.))
                            .rounded_clip(self.round_clip),
                    );
                }
                RowPiece::Glyph {
                    at: [x, y],
                    image,
                    colored,
                    color,
                    dim,
                } => {
                    let x = self.origin[0] + x * zx;
                    let y = self.origin[1] + (y + row_y) * zy;
                    let alpha = if *dim { 0.5 } else { 1. };
                    let tint = self.color(if *colored { [255; 4] } else { *color }, alpha);
                    // The glyph's own size, as `Item::Text` draws its bitmap: snapped unless stretched.
                    let [w, h] = image.size.map(|side| side as f32 / self.scale);
                    let rect = if self.stretched {
                        let [w, h] = [w * self.resample, h * self.resample];
                        [x, y, w * self.stretch[0], h * self.stretch[1]]
                    } else {
                        let [x, y] = snap([x, y], self.scale);
                        [x, y, w, h]
                    };
                    draws.push(
                        Draw::image_in(image, rect, [0.; 4], self.clip, tint)
                            .rounded_clip(self.round_clip),
                    );
                }
            }
        }
    }
}

// Text is rasterized at zoom steps of 2^(k / STEPS) so an animated scale reuses one bitmap per step; the GPU
// stretches it to the exact zoom. Steps per octave: 8 gives ~9% steps.
const ZOOM_STEPS_PER_OCTAVE: f32 = 8.;
// A zoom this close to a step (or to 1.0) is used exactly, so settled UI renders pixel-exact.
const ZOOM_EPSILON: f32 = 1e-4;

// The zoom text is rasterized at: the next step above `zoom`, so the GPU only downscales and glyphs stay crisp.
fn raster_zoom(zoom: f32) -> f32 {
    if !(zoom > 0. && zoom.is_finite()) {
        return zoom;
    }
    let steps = zoom.log2() * ZOOM_STEPS_PER_OCTAVE;
    if (zoom - 2f32.powf(steps.round() / ZOOM_STEPS_PER_OCTAVE)).abs() <= ZOOM_EPSILON {
        return zoom;
    }
    2f32.powf(steps.ceil() / ZOOM_STEPS_PER_OCTAVE)
}

// Bitmaps are drawn 1:1 with device pixels: a fractional origin would blur them through filtering.
fn snap(point: [f32; 2], scale: f32) -> [f32; 2] {
    point.map(|v| (v * scale).round() / scale)
}

fn snap_rect(rect: Rect, scale: f32) -> Rect {
    rect.map(|v| (v * scale).round() / scale)
}

// An app image whose pixels exactly fill its rectangle is drawn 1:1, snapped like a bitmap; None: it is stretched.
fn one_to_one(rect: Rect, size: [u32; 2], scale: f32) -> Option<Rect> {
    let [x, y, w, h] = rect;
    let fits = [w, h]
        .iter()
        .zip(size)
        .all(|(&side, pixels)| (side * scale).round() == pixels as f32);
    if !fits {
        return None;
    }
    let [x, y] = snap([x, y], scale);
    Some([x, y, size[0] as f32 / scale, size[1] as f32 / scale])
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsnir::{host::PixelFormat, text::TextEngine};
    use std::time::{Duration, Instant};

    const WHITE: [u8; 4] = [255; 4];

    fn renderer() -> Renderer {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = pollster::block_on(instance.request_adapter(&Default::default()))
            .expect("a GPU adapter");
        Renderer::new(&adapter, wgpu::TextureFormat::Rgba8Unorm).expect("a renderer")
    }

    // Runs the app until it has mounted and gone quiet.
    fn mounted(host: &mut Host) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut quiet = 0;
        while quiet < 3 {
            assert!(Instant::now() < deadline, "the app did not settle");
            host.poll();
            let frame = host.frame(640., 560., 1., 4096);
            quiet = if frame.animating || host.busy() {
                0
            } else {
                quiet + 1
            };
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn image_of(items: &[Item]) -> ImageData {
        items
            .iter()
            .find_map(|item| match item {
                Item::Image { image, .. } => Some(image.clone()),
                _ => None,
            })
            .expect("the image")
    }

    // Draws the next host frame with `view`. Returns the image as the host sent it.
    fn draw(view: &mut View, host: &mut Host, renderer: &mut Renderer) -> ImageData {
        let frame = host.frame(640., 560., 1., 4096);
        let image = image_of(&frame.items);
        view.draws(host, renderer, frame.items, 1.);
        image
    }

    // The color channels of the texture `view` holds for `image`, read back over black: transparent pixels show
    // as black, so alpha is left out and compared with the host's color channels.
    fn texels(view: &View, renderer: &mut Renderer, image: &ImageData) -> Vec<u8> {
        let [w, h] = image.size;
        let entry = &view.dynamic[&image.generation];
        let rect = [0., 0., w as f32, h as f32];
        let draws = [Draw::image_in(&entry.image, rect, [0.; 4], rect, WHITE)];
        let (stride, bytes) = renderer.read(image.size, 1., &draws).unwrap();
        bytes
            .chunks(stride)
            .flat_map(|row| {
                row[..w as usize * 4]
                    .chunks(4)
                    .flat_map(|px| px[..3].to_vec())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn colors(image: &ImageData) -> Vec<u8> {
        image.rgba.chunks(4).flat_map(|px| px[..3].to_vec()).collect()
    }

    fn host_with_image(size: [u32; 2]) -> Host {
        let mut host = Host::new(jsnir::apps::IMAGES.into(), "{}".into(), TextEngine::default());
        mounted(&mut host);
        host.create_dynamic_image("a".into(), size, PixelFormat::Rgba8);
        host
    }

    #[test]
    fn views_that_skip_frames_all_end_on_the_host_pixels() {
        let mut host = host_with_image([4, 4]);
        let mut renderer = renderer();
        let (mut one, mut two, mut three) = (View::default(), View::default(), View::default());
        draw(&mut one, &mut host, &mut renderer);
        draw(&mut three, &mut host, &mut renderer);

        host.update_dynamic_image("a", [0, 0, 2, 2], &[1, 2, 3, 255].repeat(4))
            .unwrap();
        draw(&mut one, &mut host, &mut renderer);
        draw(&mut three, &mut host, &mut renderer);

        host.update_dynamic_image("a", [2, 2, 2, 2], &[9, 8, 7, 255].repeat(4))
            .unwrap();
        let image = draw(&mut one, &mut host, &mut renderer);
        // `two` never drew update A: it catches up from nothing, and `three` replays only update B.
        let two_image = draw(&mut two, &mut host, &mut renderer);
        let three_image = draw(&mut three, &mut host, &mut renderer);
        assert_eq!(image.seq, 2);
        assert_eq!(image.rgba[..4], [1, 2, 3, 255]);
        for (view, image) in [(&one, &image), (&two, &two_image), (&three, &three_image)] {
            assert_eq!(texels(view, &mut renderer, image), colors(image));
        }
    }

    #[test]
    fn calling_frame_twice_without_drawing_loses_no_update() {
        let mut host = host_with_image([4, 4]);
        let mut renderer = renderer();
        let mut view = View::default();
        draw(&mut view, &mut host, &mut renderer);
        host.update_dynamic_image("a", [1, 1, 2, 2], &[5, 6, 7, 255].repeat(4))
            .unwrap();
        // A frame that is computed and dropped, then the next one, which is drawn.
        let _dropped = host.frame(640., 560., 1., 4096);
        let image = draw(&mut view, &mut host, &mut renderer);
        assert_eq!(texels(&view, &mut renderer, &image), colors(&image));
    }

    #[test]
    fn a_view_behind_the_pruned_history_writes_the_whole_image() {
        let mut host = host_with_image([4, 4]);
        let mut renderer = renderer();
        let (mut far, mut near) = (View::default(), View::default());
        draw(&mut far, &mut host, &mut renderer);
        for i in 0..10u32 {
            host.update_dynamic_image("a", [i % 4, i / 4, 1, 1], &[i as u8, 0, 0, 255])
                .unwrap();
            if i == 1 {
                draw(&mut near, &mut host, &mut renderer);
            }
        }
        let image = draw(&mut far, &mut host, &mut renderer);
        assert_eq!((image.seq, image.base_seq), (10, 2));
        // `far` shows seq 0 < base 2: it cannot replay what was pruned, so it writes everything.
        assert_eq!(texels(&far, &mut renderer, &image), colors(&image));
        assert_eq!(far.dynamic[&image.generation].seq, 10);
        // `near` shows seq 2 = base: the kept rectangles are enough.
        let image = draw(&mut near, &mut host, &mut renderer);
        assert_eq!(texels(&near, &mut renderer, &image), colors(&image));
    }

    const INTER: &[u8] = include_bytes!("../../../assets/fonts/Inter-Regular.ttf");
    const RED: Color = [255, 0, 0, 255];
    const BLUE: Color = [0, 0, 255, 255];
    // The readback target is cleared to opaque black.
    const CLEAR: [u8; 4] = [0, 0, 0, 255];

    // A 10 x 20 logical cell grid "g" of Inter at 20 px, placed at the top-left of a 200 x 100 target.
    fn grid_host(cols: u16, rows: u16) -> Host {
        let app = r#"
            function App() {
                return h(TextGrid, { source: "g", cellWidth: 10, cellHeight: 20,
                    font: { family: "Inter", size: 20 }, style: { width: 100, height: 40 } });
            }
            mount(App);
        "#;
        let mut host = Host::new(
            format!("{}\n{app}", jsnir::apps::SDK),
            "{}".into(),
            TextEngine::default(),
        );
        host.add_font(INTER.to_vec());
        mounted(&mut host);
        host.set_grid_size("g", cols, rows);
        host
    }

    fn cell(text: &str, fg: Color) -> GridCell {
        GridCell {
            text: text.into(),
            fg,
            bg: None,
            flags: CellFlags::default(),
            underline: None,
        }
    }

    // Draws the next frame of `host` with `view` into a 200 x 100 target. Returns the grid's rectangle, the RGBA
    // pixels of the target (row stride in bytes) and the draws.
    fn grid_pixels(
        view: &mut View,
        host: &mut Host,
        renderer: &mut Renderer,
    ) -> (Rect, usize, Vec<u8>) {
        let frame = host.frame(200., 100., 1., 4096);
        let rect = frame
            .items
            .iter()
            .find_map(|item| match item {
                Item::Grid { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("the grid");
        let draws = view.draws(host, renderer, frame.items, 1.);
        let (stride, bytes) = renderer.read([200, 100], 1., &draws).unwrap();
        (rect, stride, bytes)
    }

    fn pixel(bytes: &[u8], stride: usize, x: usize, y: usize) -> [u8; 4] {
        bytes[y * stride + x * 4..][..4].try_into().unwrap()
    }

    #[test]
    fn a_cell_background_paints_its_rect() {
        let (mut host, mut renderer, mut view) = (grid_host(3, 1), renderer(), View::default());
        let blue_cell = |flags| GridCell {
            bg: Some(BLUE),
            flags,
            ..cell(" ", RED)
        };
        host.set_grid_rows(
            "g",
            [(
                0,
                vec![
                    blue_cell(CellFlags::default()),
                    blue_cell(CellFlags::default()),
                    cell(" ", RED),
                ],
            )],
        );
        let (rect, stride, bytes) = grid_pixels(&mut view, &mut host, &mut renderer);
        let (x, y) = (rect[0] as usize, rect[1] as usize);
        assert_eq!(pixel(&bytes, stride, x + 5, y + 10), BLUE);
        assert_eq!(pixel(&bytes, stride, x + 15, y + 10), BLUE);
        // The third cell has no background: nothing is painted there.
        assert_eq!(pixel(&bytes, stride, x + 25, y + 10), CLEAR);
    }

    #[test]
    fn the_same_glyph_in_two_cells_is_rasterized_once() {
        let (mut host, mut renderer, mut view) = (grid_host(2, 1), renderer(), View::default());
        host.set_grid_rows("g", [(0, vec![cell("M", RED), cell("M", RED)])]);
        grid_pixels(&mut view, &mut host, &mut renderer);
        assert_eq!(view.glyph_rasters, 1);
    }

    #[test]
    fn an_unchanged_row_is_not_lowered_again() {
        let (mut host, mut renderer, mut view) = (grid_host(1, 2), renderer(), View::default());
        host.set_grid_rows("g", [(0, vec![cell("A", RED)]), (1, vec![cell("B", RED)])]);
        grid_pixels(&mut view, &mut host, &mut renderer);
        assert_eq!(view.rows_lowered, 2);
        grid_pixels(&mut view, &mut host, &mut renderer);
        assert_eq!(view.rows_lowered, 2);
        host.set_grid_rows("g", [(1, vec![cell("C", RED)])]);
        grid_pixels(&mut view, &mut host, &mut renderer);
        assert_eq!(view.rows_lowered, 3);
    }

    #[test]
    fn a_glyph_is_tinted_with_its_foreground() {
        let (mut host, mut renderer, mut view) = (grid_host(1, 1), renderer(), View::default());
        host.set_grid_rows("g", [(0, vec![cell("M", RED)])]);
        let (rect, stride, bytes) = grid_pixels(&mut view, &mut host, &mut renderer);
        let (x0, y0) = (rect[0] as usize, rect[1] as usize);
        let mut inked = 0;
        for y in y0..y0 + 100 {
            for x in x0..x0 + 200 {
                let [r, g, b, _] = pixel(&bytes, stride, x, y);
                let inside = x < x0 + 10 && y < y0 + 20;
                if pixel(&bytes, stride, x, y) == CLEAR {
                    continue;
                }
                assert!(inside, "ink outside the cell at ({x}, {y})");
                assert!(
                    r > 0 && g == 0 && b == 0,
                    "not red at ({x}, {y}): {:?}",
                    [r, g, b]
                );
                inked += 1;
            }
        }
        assert!(inked > 0, "the glyph drew nothing");
    }

    #[test]
    fn a_wide_cell_spans_two_cells_and_its_spacer_draws_nothing() {
        let (mut host, mut renderer, mut view) = (grid_host(3, 1), renderer(), View::default());
        // The glyph of a 20 px "M" is wider than one 10 px cell: a wide one shows ink past the first cell.
        let wide = GridCell {
            flags: CellFlags::WIDE,
            ..cell("M", RED)
        };
        let spacer = GridCell {
            flags: CellFlags::WIDE_SPACER,
            ..cell("M", RED)
        };
        let ink_past_first_cell = |bytes: &[u8], stride: usize, rect: Rect| {
            let (x0, y0) = (rect[0] as usize, rect[1] as usize);
            (x0 + 10..x0 + 30).any(|x| (y0..y0 + 20).any(|y| pixel(bytes, stride, x, y) != CLEAR))
        };
        host.set_grid_rows("g", [(0, vec![wide, cell(" ", RED), cell(" ", RED)])]);
        let (rect, stride, bytes) = grid_pixels(&mut view, &mut host, &mut renderer);
        assert!(ink_past_first_cell(&bytes, stride, rect));

        host.set_grid_rows(
            "g",
            [(0, vec![cell("M", RED), cell(" ", RED), cell(" ", RED)])],
        );
        let (rect, stride, bytes) = grid_pixels(&mut view, &mut host, &mut renderer);
        assert!(!ink_past_first_cell(&bytes, stride, rect));

        // A spacer with a glyph of its own draws nothing.
        host.set_grid_rows("g", [(0, vec![cell(" ", RED), spacer, cell(" ", RED)])]);
        let (rect, stride, bytes) = grid_pixels(&mut view, &mut host, &mut renderer);
        assert!(!ink_past_first_cell(&bytes, stride, rect));
        assert!((rect[0] as usize..rect[0] as usize + 30).all(|x| pixel(
            &bytes,
            stride,
            x,
            rect[1] as usize + 10
        ) == CLEAR));
    }

    // A text of logical layout `[120, 24]`, as the host lays it out, scaled by `zoom` (and `stretch` for kx != ky).
    fn scaled_text(zoom: f32, stretch: [f32; 2]) -> Item {
        Item::Text {
            rect: [10., 10., 120. * zoom * stretch[0], 24. * zoom * stretch[1]],
            text: "Modal title".into(),
            spans: None,
            style: TextStyle {
                size: 16.,
                line_height: 24.,
                ..TextStyle::default()
            },
            wrap: false,
            zoom,
            stretch,
            clip: [0., 0., 640., 560.],
            round_clip: None,
        }
    }

    // The size of the one text quad `view` drew, and the size an unquantized draw gets: the bitmap rasterized at the
    // exact zoom, stretched by `stretch`.
    fn text_quad(
        view: &mut View,
        host: &mut Host,
        renderer: &mut Renderer,
        item: Item,
    ) -> ([f32; 2], [f32; 2]) {
        let Item::Text { zoom, stretch, .. } = item else {
            unreachable!()
        };
        let exact = host
            .raster_text(
                &[jsnir::tree::Span {
                    text: "Modal title".into(),
                    ..Default::default()
                }],
                [120., 24.],
                zoom,
                false,
                4096,
                TextStyle {
                    size: 16.,
                    line_height: 24.,
                    ..TextStyle::default()
                },
            )
            .expect("a bitmap");
        let want = [0, 1].map(|axis| exact.size[axis] as f32 * stretch[axis]);
        let draws = view.draws(host, renderer, vec![item], 1.);
        let shape = draws
            .iter()
            .find_map(|draw| match draw {
                Draw::Shape(shape) => Some(shape.rect()),
                _ => None,
            })
            .expect("the text quad");
        ([shape[2], shape[3]], want)
    }

    fn text_host() -> Host {
        let mut host = Host::new(
            jsnir::apps::IMAGES.into(),
            "{}".into(),
            TextEngine::default(),
        );
        host.add_font(INTER.to_vec());
        mounted(&mut host);
        host
    }

    #[test]
    fn text_at_nearby_zooms_rasterizes_once_and_keeps_its_size() {
        let (mut host, mut renderer, mut view) = (text_host(), renderer(), View::default());
        for zoom in [0.93, 0.95, 0.97] {
            let (quad, want) = text_quad(
                &mut view,
                &mut host,
                &mut renderer,
                scaled_text(zoom, [1., 1.]),
            );
            for (got, want) in quad.iter().zip(want) {
                assert!(
                    (got - want).abs() <= 1.,
                    "quad {quad:?} is not {want:?} at zoom {zoom}"
                );
            }
        }
        // All three draw from the bitmap of the step above them, 1.0.
        assert_eq!(view.text_rasters, 1);
    }

    #[test]
    fn text_at_zoom_one_is_rasterized_at_one() {
        let (mut host, mut renderer, mut view) = (text_host(), renderer(), View::default());
        let (quad, _) = text_quad(
            &mut view,
            &mut host,
            &mut renderer,
            scaled_text(1., [1., 1.]),
        );
        assert_eq!(view.text_rasters, 1);
        // Drawn 1:1 with the bitmap the host makes at zoom 1: its width is the logical width, snapped.
        let bitmap = host
            .raster_text(
                &[jsnir::tree::Span {
                    text: "Modal title".into(),
                    ..Default::default()
                }],
                [120., 24.],
                1.,
                false,
                4096,
                TextStyle {
                    size: 16.,
                    line_height: 24.,
                    ..TextStyle::default()
                },
            )
            .expect("a bitmap");
        assert_eq!(quad[0], bitmap.size[0] as f32);
        assert_eq!(quad[1], bitmap.size[1] as f32);
    }

    // `grid_host`, inside a box scaled by `scale`: its cells are drawn at `scale` times their logical size.
    fn scaled_grid_host(scale: f32) -> Host {
        let app = format!(
            r#"
            function App() {{
                return h(Box, {{ style: {{ width: 200, height: 100 }}, paint: {{ scale: {scale} }} }},
                    h(TextGrid, {{ source: "g", cellWidth: 10, cellHeight: 20,
                        font: {{ family: "Inter", size: 20 }}, style: {{ width: 100, height: 40 }} }}));
            }}
            mount(App);
        "#
        );
        let mut host = Host::new(
            format!("{}\n{app}", jsnir::apps::SDK),
            "{}".into(),
            TextEngine::default(),
        );
        host.add_font(INTER.to_vec());
        mounted(&mut host);
        host.set_grid_size("g", 1, 1);
        host
    }

    // The red coverage (R / 255, summed) of the glyph of a grid scaled by `scale`, and its grid's rectangle.
    fn glyph_coverage(scale: f32) -> (f32, Rect) {
        let mut host = scaled_grid_host(scale);
        let (mut renderer, mut view) = (renderer(), View::default());
        host.set_grid_rows("g", [(0, vec![cell("M", RED)])]);
        let (rect, stride, bytes) = grid_pixels(&mut view, &mut host, &mut renderer);
        assert_eq!(view.glyph_rasters, 1);
        let (x0, y0) = (rect[0] as usize, rect[1] as usize);
        // The cell and a margin past it, within the 200 x 100 target.
        let coverage = (y0..(y0 + 30).min(100))
            .flat_map(|y| (x0..(x0 + 15).min(200)).map(move |x| (x, y)))
            .map(|(x, y)| f32::from(pixel(&bytes, stride, x, y)[0]) / 255.)
            .sum();
        (coverage, rect)
    }

    #[test]
    fn a_glyph_in_a_scaled_grid_covers_its_scaled_cell() {
        let (full, _) = glyph_coverage(1.);
        let (scaled, _) = glyph_coverage(0.93);
        assert!(full > 0., "the glyph drew nothing");
        // Area scales with the square of the zoom: 0.93 * 0.93 = 0.865. Drawn at the unscaled size it would be 1.0.
        let ratio = scaled / full;
        assert!((0.80..0.93).contains(&ratio), "coverage ratio {ratio}");
    }

    #[test]
    fn text_with_kx_neq_ky_still_stretches_to_its_rect() {
        let (mut host, mut renderer, mut view) = (text_host(), renderer(), View::default());
        for (zoom, stretch) in [(1., [1.5, 1.]), (0.93, [1.2, 1.])] {
            let (quad, want) = text_quad(
                &mut view,
                &mut host,
                &mut renderer,
                scaled_text(zoom, stretch),
            );
            for (got, want) in quad.iter().zip(want) {
                assert!(
                    (got - want).abs() <= 1.,
                    "quad {quad:?} is not {want:?} at {zoom}"
                );
            }
        }
    }
}

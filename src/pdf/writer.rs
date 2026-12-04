use crate::error::{Result, RupdfError};
use crate::pdf::{encode_glyphs, FontEmbedder};
use crate::resources::{LoadedFont, LoadedImage, LoadedResources};
use crate::runs::{self, ResolvedChar};
use crate::types::*;
use pdf_writer::{Content, Date, Filter, Finish, Name, Pdf, Rect, Ref, Str, TextStr};
use std::collections::BTreeMap;

/// (alias, font) entries describing a primary-plus-fallback font chain.
/// Tuple values are Copy because they hold borrowed references.
type FontChain<'a> = Vec<(&'a str, &'a LoadedFont)>;

fn build_chain<'a>(
    resources: &'a LoadedResources,
    primary: &'a str,
    fallback: &'a [String],
) -> Result<FontChain<'a>> {
    let mut chain: FontChain<'a> = Vec::with_capacity(1 + fallback.len());
    chain.push((primary, resources.get_font(primary)?));
    for alias in fallback {
        chain.push((alias.as_str(), resources.get_font(alias)?));
    }
    Ok(chain)
}

fn chain_fonts<'a>(chain: &FontChain<'a>) -> Vec<&'a LoadedFont> {
    chain.iter().map(|(_, f)| *f).collect()
}

fn chain_aliases<'a>(chain: &FontChain<'a>) -> Vec<&'a str> {
    chain.iter().map(|(n, _)| *n).collect()
}

/// Lazily create embedders for the fonts referenced by `resolved`, and
/// register the (char, glyph_id) for each resolved char on its embedder.
fn register_resolved_chars<'a>(
    resolved: &[ResolvedChar],
    chain: &FontChain<'a>,
    font_embedders: &mut BTreeMap<String, FontEmbedder<'a>>,
    alias_to_ps: &mut BTreeMap<String, String>,
) {
    for c in resolved {
        let Some((idx, gid)) = c.glyph else { continue };
        let (alias, font) = chain[idx];
        alias_to_ps
            .entry(alias.to_string())
            .or_insert_with(|| font.postscript_name.clone());
        let embedder = font_embedders
            .entry(alias.to_string())
            .or_insert_with(|| FontEmbedder::new(font, alias));
        embedder.use_glyph(c.ch, gid);
    }
}

/// Main PDF generator
pub struct PdfGenerator<'a> {
    doc: &'a Document,
    resources: &'a LoadedResources,
    compress: bool,
}

impl<'a> PdfGenerator<'a> {
    pub fn new(doc: &'a Document, resources: &'a LoadedResources, compress: bool) -> Self {
        Self {
            doc,
            resources,
            compress,
        }
    }

    pub fn generate(&self) -> Result<Vec<u8>> {
        let mut pdf = Pdf::new();
        let mut ref_alloc = Ref::new(1);

        // Allocate refs for catalog and page tree
        let catalog_ref = ref_alloc.bump();
        let page_tree_ref = ref_alloc.bump();

        // First pass: collect all used fonts and images
        let mut font_embedders: BTreeMap<String, FontEmbedder> = BTreeMap::new();
        // Track each unique (image_ref, size) for per-size 300 DPI embedding
        // Key: "imagename_WxH" where W/H are display points rounded to int
        // Value: (original image_ref, width_pts, height_pts)
        let mut image_usages: BTreeMap<String, (String, f32, f32)> = BTreeMap::new();
        // Map user alias -> PostScript name for font references
        let mut alias_to_ps: BTreeMap<String, String> = BTreeMap::new();

        for page in &self.doc.pages {
            for element in &page.elements {
                match element {
                    Element::Text(t) => {
                        let chain = build_chain(self.resources, &t.font, &t.font_fallback)?;
                        let chain_refs = chain_fonts(&chain);
                        let chain_names = chain_aliases(&chain);
                        let resolved = runs::resolve(
                            &t.text, &chain_refs, &chain_names, t.missing_glyph_policy,
                        )?;
                        register_resolved_chars(&resolved, &chain, &mut font_embedders, &mut alias_to_ps);
                    }
                    Element::TextBox(tb) => {
                        let chain = build_chain(self.resources, &tb.font, &tb.font_fallback)?;
                        let chain_refs = chain_fonts(&chain);
                        let chain_names = chain_aliases(&chain);
                        let resolved = runs::resolve(
                            &tb.text, &chain_refs, &chain_names, tb.missing_glyph_policy,
                        )?;
                        register_resolved_chars(&resolved, &chain, &mut font_embedders, &mut alias_to_ps);
                    }
                    Element::Barcode(b) if b.human_readable => {
                        // Barcode HR text uses a single font (no fallback in this
                        // element type). Resolve through the same machinery with
                        // a length-1 chain so encoding stays uniform.
                        let chain = build_chain(self.resources, &b.font, &[])?;
                        let chain_refs = chain_fonts(&chain);
                        let chain_names = chain_aliases(&chain);
                        // For GS1-128, the human-readable text is the parenthesized
                        // form, which adds '(' and ')' glyphs not present in `value`.
                        let hr_text = match b.kind {
                            crate::types::BarcodeKind::Gs1_128 => {
                                let fields = rubar_core::gs1::parse(&b.value)
                                    .map_err(|e| RupdfError::InvalidBarcode {
                                        value: b.value.clone(),
                                        reason: e.to_string(),
                                    })?;
                                rubar_core::gs1::format_human_readable(&fields)
                            }
                            crate::types::BarcodeKind::Code128 => b.value.clone(),
                            crate::types::BarcodeKind::UpcA => upc_a_digits(&b.value)?,
                        };
                        let resolved = runs::resolve(
                            &hr_text, &chain_refs, &chain_names, MissingGlyphPolicy::Drop,
                        )?;
                        register_resolved_chars(&resolved, &chain, &mut font_embedders, &mut alias_to_ps);
                    }
                    Element::Image(img) => {
                        // Check image type to determine tracking strategy
                        let loaded = self.resources.get_image(&img.image_ref)?;
                        let (src_w, src_h) = loaded.dimensions();
                        // Compute final render dimensions
                        let (final_w, final_h) = Self::compute_image_dimensions(
                            src_w, src_h, img.w, img.h
                        );
                        let key = match loaded {
                            LoadedImage::Svg { .. } => {
                                // SVGs are vector - use original name, size 0x0 as placeholder
                                img.image_ref.clone()
                            }
                            LoadedImage::Raster { .. } => {
                                // Raster images get per-size entries for 300 DPI
                                Self::image_size_key(&img.image_ref, final_w, final_h)
                            }
                        };
                        image_usages.entry(key).or_insert_with(|| {
                            (img.image_ref.clone(), final_w, final_h)
                        });
                    }
                    _ => {}
                }
            }
        }

        // Allocate refs for fonts (5 refs each: Type0, CIDFont, Descriptor, CMap, FontFile)
        // Use PostScript names as keys for font_refs (for page resources)
        let mut font_refs: BTreeMap<String, Ref> = BTreeMap::new();
        let mut font_all_refs: BTreeMap<String, (Ref, Ref, Ref, Ref, Ref)> = BTreeMap::new();
        for font_alias in font_embedders.keys() {
            let ps_name = alias_to_ps.get(font_alias)
                .expect("font alias was inserted in first pass");
            let type0_ref = ref_alloc.bump();
            let cid_ref = ref_alloc.bump();
            let desc_ref = ref_alloc.bump();
            let cmap_ref = ref_alloc.bump();
            let file_ref = ref_alloc.bump();
            font_refs.insert(ps_name.clone(), type0_ref);
            font_all_refs.insert(font_alias.clone(), (type0_ref, cid_ref, desc_ref, cmap_ref, file_ref));
        }

        // Allocate refs for images (one per unique size)
        let mut image_refs: BTreeMap<String, Ref> = BTreeMap::new();
        for size_key in image_usages.keys() {
            image_refs.insert(size_key.clone(), ref_alloc.bump());
        }

        // Allocate refs for pages
        let mut page_refs: Vec<Ref> = Vec::with_capacity(self.doc.pages.len());
        let mut content_refs: Vec<Ref> = Vec::with_capacity(self.doc.pages.len());
        for _ in &self.doc.pages {
            page_refs.push(ref_alloc.bump());
            content_refs.push(ref_alloc.bump());
        }

        // Allocate refs for alpha graphics states (we'll create a few common ones)
        let mut alpha_states: BTreeMap<u8, Ref> = BTreeMap::new();
        for alpha in [255u8, 191, 127, 63] {
            alpha_states.insert(alpha, ref_alloc.bump());
        }

        // Write catalog
        pdf.catalog(catalog_ref).pages(page_tree_ref);

        // Write document info
        if self.doc.metadata.title.is_some()
            || self.doc.metadata.author.is_some()
            || self.doc.metadata.subject.is_some()
            || self.doc.metadata.creator.is_some()
            || self.doc.metadata.creation_date.is_some()
        {
            let info_ref = ref_alloc.bump();
            let mut info = pdf.document_info(info_ref);
            if let Some(title) = &self.doc.metadata.title {
                info.title(TextStr(title));
            }
            if let Some(author) = &self.doc.metadata.author {
                info.author(TextStr(author));
            }
            if let Some(subject) = &self.doc.metadata.subject {
                info.subject(TextStr(subject));
            }
            if let Some(creator) = &self.doc.metadata.creator {
                info.creator(TextStr(creator));
            }
            if let Some(date_str) = &self.doc.metadata.creation_date {
                if let Some(date) = parse_pdf_date(date_str) {
                    info.creation_date(date);
                }
            }
            info.finish();
        }

        // Write page tree
        let mut pages = pdf.pages(page_tree_ref);
        pages.kids(page_refs.iter().copied());
        pages.count(self.doc.pages.len() as i32);
        pages.finish();

        // Write alpha graphics states
        for (&alpha, &state_ref) in &alpha_states {
            let alpha_f = alpha as f32 / 255.0;
            let mut gs = pdf.ext_graphics(state_ref);
            gs.non_stroking_alpha(alpha_f);
            gs.stroking_alpha(alpha_f);
            gs.finish();
        }

        // Write fonts
        for (font_name, embedder) in &font_embedders {
            let (type0_ref, cid_ref, desc_ref, cmap_ref, file_ref) = font_all_refs[font_name];
            embedder.embed(&mut pdf, type0_ref, cid_ref, desc_ref, cmap_ref, file_ref)?;
        }

        // Write images (each size gets its own XObject at 300 DPI)
        for (size_key, &image_ref) in &image_refs {
            let (image_name, w, h) = image_usages.get(size_key)
                .expect("size_key was inserted in first pass");
            let loaded = self.resources.get_image(image_name)?;
            self.write_image(&mut pdf, image_ref, loaded, image_name, (*w, *h))?;
        }

        // Write pages and content
        for (i, page) in self.doc.pages.iter().enumerate() {
            let page_ref = page_refs[i];
            let content_ref = content_refs[i];

            // Generate content stream
            let content_data = self.render_page_content(page, &font_embedders, &alias_to_ps, &image_refs, &alpha_states)?;

            // Write content stream
            let mut stream = pdf.stream(content_ref, &content_data);
            if self.compress {
                stream.filter(Filter::FlateDecode);
            }
            stream.finish();

            // Write page dictionary
            let mut page_dict = pdf.page(page_ref);
            page_dict.parent(page_tree_ref);
            page_dict.media_box(Rect::new(0.0, 0.0, page.width, page.height));

            // Page resources
            let mut resources = page_dict.resources();

            // Font resources
            if !font_refs.is_empty() {
                let mut fonts = resources.fonts();
                for (font_name, &font_ref) in &font_refs {
                    fonts.pair(Name(font_name.as_bytes()), font_ref);
                }
                fonts.finish();
            }

            // Image resources (XObjects)
            if !image_refs.is_empty() {
                let mut xobjects = resources.x_objects();
                for (img_name, &img_ref) in &image_refs {
                    xobjects.pair(Name(img_name.as_bytes()), img_ref);
                }
                xobjects.finish();
            }

            // Graphics state resources
            if !alpha_states.is_empty() {
                let mut ext_g = resources.ext_g_states();
                for (&alpha, &state_ref) in &alpha_states {
                    let name = format!("A{}", alpha);
                    ext_g.pair(Name(name.as_bytes()), state_ref);
                }
                ext_g.finish();
            }

            resources.finish();
            page_dict.contents(content_ref);
            page_dict.finish();
        }

        Ok(pdf.finish())
    }

    fn render_page_content(
        &self,
        page: &Page,
        font_embedders: &BTreeMap<String, FontEmbedder>,
        alias_to_ps: &BTreeMap<String, String>,
        _image_refs: &BTreeMap<String, Ref>,
        alpha_states: &BTreeMap<u8, Ref>,
    ) -> Result<Vec<u8>> {
        let mut content = Content::new();

        // Draw background if not white
        if page.background.r != 255 || page.background.g != 255 || page.background.b != 255 || page.background.a != 255 {
            content.save_state();

            let (r, g, b) = page.background.to_rgb_floats();

            // Set alpha if needed
            if page.background.a != 255 {
                let alpha_name = self.get_alpha_state_name(page.background.a, alpha_states);
                content.set_parameters(Name(alpha_name.as_bytes()));
            }

            content.set_fill_rgb(r, g, b);
            content.rect(0.0, 0.0, page.width, page.height);
            content.fill_nonzero();

            content.restore_state();
        }

        // Render elements
        for element in &page.elements {
            match element {
                Element::Text(t) => {
                    self.render_text(&mut content, t, page.height, font_embedders, alias_to_ps, alpha_states)?;
                }
                Element::TextBox(tb) => {
                    self.render_textbox(&mut content, tb, page.height, font_embedders, alias_to_ps, alpha_states)?;
                }
                Element::Rect(r) => {
                    self.render_rect(&mut content, r, page.height, alpha_states);
                }
                Element::Line(l) => {
                    self.render_line(&mut content, l, page.height, alpha_states);
                }
                Element::Image(img) => {
                    self.render_image(&mut content, img, page.height)?;
                }
                Element::Barcode(b) => {
                    self.render_barcode(&mut content, b, page.height, font_embedders, alias_to_ps, alpha_states)?;
                }
                Element::QRCode(qr) => {
                    self.render_qrcode(&mut content, qr, page.height, alpha_states)?;
                }
                Element::DataMatrix(dm) => {
                    self.render_datamatrix(&mut content, dm, page.height, alpha_states)?;
                }
            }
        }

        let data = content.finish();

        if self.compress {
            // Use zlib format (not raw deflate) - PDF FlateDecode expects zlib header/checksum
            Ok(miniz_oxide::deflate::compress_to_vec_zlib(&data, 6))
        } else {
            Ok(data)
        }
    }

    fn get_alpha_state_name(&self, alpha: u8, alpha_states: &BTreeMap<u8, Ref>) -> String {
        // Find closest alpha state
        let closest = alpha_states.keys()
            .min_by_key(|&&a| (a as i16 - alpha as i16).abs())
            .copied()
            .unwrap_or(255);
        format!("A{}", closest)
    }

    fn render_text(
        &self,
        content: &mut Content,
        text: &TextElement,
        page_height: f32,
        _font_embedders: &BTreeMap<String, FontEmbedder>,
        alias_to_ps: &BTreeMap<String, String>,
        alpha_states: &BTreeMap<u8, Ref>,
    ) -> Result<()> {
        let chain = build_chain(self.resources, &text.font, &text.font_fallback)?;
        let chain_refs = chain_fonts(&chain);
        let chain_names = chain_aliases(&chain);

        // Primary font drives metrics — fallback chars share its baseline
        // so they don't shift line positioning.
        let primary = chain_refs[0];
        let cap_height_pts = primary.cap_height_pts(text.size);
        let baseline_y = match text.vertical_anchor {
            VerticalAnchor::Baseline => page_height - text.y,
            VerticalAnchor::Capline => page_height - text.y - cap_height_pts,
            VerticalAnchor::Center => page_height - text.y - cap_height_pts / 2.0,
        };

        let resolved = runs::resolve(
            &text.text, &chain_refs, &chain_names, text.missing_glyph_policy,
        )?;
        let total_width = runs::measure(&resolved, &chain_refs, text.size);
        let x = match text.align {
            TextAlign::Left => text.x,
            TextAlign::Center => text.x - total_width / 2.0,
            TextAlign::Right => text.x - total_width,
        };

        let render_runs = runs::group_runs(&resolved, &chain_names);
        if render_runs.is_empty() {
            return Ok(());
        }

        content.save_state();

        if text.color.a != 255 {
            let alpha_name = self.get_alpha_state_name(text.color.a, alpha_states);
            content.set_parameters(Name(alpha_name.as_bytes()));
        }

        let (r, g, b) = text.color.to_rgb_floats();
        content.set_fill_rgb(r, g, b);

        content.begin_text();
        content.next_line(x, baseline_y);
        for run in &render_runs {
            let ps_name = alias_to_ps
                .get(run.font_alias)
                .expect("font alias was collected in first pass");
            content.set_font(Name(ps_name.as_bytes()), text.size);
            let bytes = encode_glyphs(&run.glyphs);
            content.show(Str(&bytes));
        }
        content.end_text();

        // Paths can't go inside a BT/ET text object, so the strike is drawn
        // after end_text but within the same save/restore so alpha still applies.
        if text.strikethrough {
            let strike_y = baseline_y + primary.strikeout_position_pts(text.size);
            let thickness = primary.strikeout_thickness_pts(text.size);
            content.set_stroke_rgb(r, g, b);
            content.set_line_width(thickness);
            content.move_to(x, strike_y);
            content.line_to(x + total_width, strike_y);
            content.stroke();
        }

        content.restore_state();

        Ok(())
    }

    fn render_textbox(
        &self,
        content: &mut Content,
        textbox: &TextBoxElement,
        page_height: f32,
        _font_embedders: &BTreeMap<String, FontEmbedder>,
        alias_to_ps: &BTreeMap<String, String>,
        alpha_states: &BTreeMap<u8, Ref>,
    ) -> Result<()> {
        let chain = build_chain(self.resources, &textbox.font, &textbox.font_fallback)?;
        let chain_refs = chain_fonts(&chain);
        let chain_names = chain_aliases(&chain);
        let primary = chain_refs[0];

        // Step 1: Compute box position from anchor point
        let box_left = match textbox.box_align_x {
            BoxAlignX::Left => textbox.x,
            BoxAlignX::Center => textbox.x - textbox.w / 2.0,
            BoxAlignX::Right => textbox.x - textbox.w,
        };
        let box_top = match textbox.box_align_y {
            BoxAlignY::Top => textbox.y,
            BoxAlignY::Center => textbox.y - textbox.h / 2.0,
            BoxAlignY::Bottom => textbox.y - textbox.h,
        };

        // Step 2: Word wrap text against the font chain
        let lines = runs::wrap(
            &textbox.text,
            &chain_refs,
            &chain_names,
            textbox.size,
            textbox.w,
            textbox.missing_glyph_policy,
        )?;
        let num_lines = lines.len();
        if num_lines == 0 {
            return Ok(());
        }

        // Step 3: Block metrics from the primary font
        let cap_height = primary.cap_height_pts(textbox.size);
        let ascender = primary.ascender_pts(textbox.size);
        let descender = primary.descender_pts(textbox.size).abs();
        let text_block_height = if num_lines == 1 {
            cap_height
        } else {
            (num_lines - 1) as f32 * textbox.line_height + cap_height
        };

        // Step 4: Calculate first line baseline Y (in user coords, relative to page top)
        let last_baseline_offset = (num_lines - 1) as f32 * textbox.line_height;

        let first_baseline_y = match textbox.text_align_y {
            TextAlignY::Top => box_top + ascender,
            TextAlignY::Capline => box_top + cap_height,
            TextAlignY::Center => box_top + (textbox.h - text_block_height) / 2.0 + cap_height,
            TextAlignY::Baseline => box_top + textbox.h - last_baseline_offset,
            TextAlignY::Bottom => box_top + textbox.h - last_baseline_offset - descender,
        };

        // Step 5: Set up clipping. Capline/Baseline intentionally place ink
        // outside the box (ascenders above the cap line, descenders below the
        // baseline), so extend the clip by that overhang on the relevant edge;
        // the clip only needs to cut off whole lines that don't fit.
        content.save_state();

        let (clip_top_extra, clip_bottom_extra) = match textbox.text_align_y {
            TextAlignY::Capline => ((ascender - cap_height).max(0.0), 0.0),
            TextAlignY::Baseline => (0.0, descender),
            _ => (0.0, 0.0),
        };
        let pdf_box_bottom = page_height - box_top - textbox.h - clip_bottom_extra;
        content.rect(
            box_left,
            pdf_box_bottom,
            textbox.w,
            textbox.h + clip_top_extra + clip_bottom_extra,
        );
        content.clip_nonzero();
        content.end_path();

        if textbox.color.a != 255 {
            let alpha_name = self.get_alpha_state_name(textbox.color.a, alpha_states);
            content.set_parameters(Name(alpha_name.as_bytes()));
        }

        let (r, g, b) = textbox.color.to_rgb_floats();
        content.set_fill_rgb(r, g, b);

        content.begin_text();

        // Step 6: Render each line. The cursor advances per Td/Tj; font is
        // switched mid-line via Tf at sub-run boundaries.
        let mut prev_x = 0.0;
        let mut prev_y = 0.0;
        for (i, line_chars) in lines.iter().enumerate() {
            if line_chars.is_empty() {
                continue;
            }

            let line_y = first_baseline_y + i as f32 * textbox.line_height;
            let pdf_y = page_height - line_y;

            let line_width = runs::measure(line_chars, &chain_refs, textbox.size);
            let line_x = match textbox.text_align_x {
                TextAlign::Left => box_left,
                TextAlign::Center => box_left + (textbox.w - line_width) / 2.0,
                TextAlign::Right => box_left + textbox.w - line_width,
            };

            let dx = line_x - prev_x;
            let dy = pdf_y - prev_y;
            content.next_line(dx, dy);
            prev_x = line_x;
            prev_y = pdf_y;

            let line_runs = runs::group_runs(line_chars, &chain_names);
            for run in &line_runs {
                let ps_name = alias_to_ps
                    .get(run.font_alias)
                    .expect("font alias was collected in first pass");
                content.set_font(Name(ps_name.as_bytes()), textbox.size);
                let bytes = encode_glyphs(&run.glyphs);
                content.show(Str(&bytes));
            }
        }

        content.end_text();
        content.restore_state();

        Ok(())
    }

    fn render_rect(
        &self,
        content: &mut Content,
        rect: &RectElement,
        page_height: f32,
        alpha_states: &BTreeMap<u8, Ref>,
    ) {
        // Save state to isolate graphics state changes
        content.save_state();

        // Convert to PDF coordinates (bottom-left origin)
        let pdf_y = page_height - rect.y - rect.h;

        // Fill if fill_color is specified
        if let Some(fill) = &rect.fill_color {
            if fill.a != 255 {
                let alpha_name = self.get_alpha_state_name(fill.a, alpha_states);
                content.set_parameters(Name(alpha_name.as_bytes()));
            }
            let (r, g, b) = fill.to_rgb_floats();
            content.set_fill_rgb(r, g, b);
            Self::draw_rect_path(content, rect.x, pdf_y, rect.w, rect.h, rect.corner_radius);
            content.fill_nonzero();
        }

        // Stroke
        if rect.stroke > 0.0 {
            if rect.stroke_color.a != 255 {
                let alpha_name = self.get_alpha_state_name(rect.stroke_color.a, alpha_states);
                content.set_parameters(Name(alpha_name.as_bytes()));
            }
            let (r, g, b) = rect.stroke_color.to_rgb_floats();
            content.set_stroke_rgb(r, g, b);
            content.set_line_width(rect.stroke);
            Self::draw_rect_path(content, rect.x, pdf_y, rect.w, rect.h, rect.corner_radius);
            content.stroke();
        }

        content.restore_state();
    }

    /// Draw a rectangle path, optionally with rounded corners
    fn draw_rect_path(content: &mut Content, x: f32, y: f32, w: f32, h: f32, radius: f32) {
        if radius <= 0.0 {
            // Simple rectangle
            content.rect(x, y, w, h);
        } else {
            // Rounded rectangle using cubic Bézier curves
            // Clamp radius to half the smallest dimension
            let r = radius.min(w / 2.0).min(h / 2.0);

            // Control point factor for quarter-circle approximation
            // k = 4/3 * (sqrt(2) - 1) ≈ 0.5523
            let k = 0.5523;
            let c = r * k;

            // Start at top-left, after the corner curve
            content.move_to(x + r, y + h);

            // Top edge (left to right)
            content.line_to(x + w - r, y + h);

            // Top-right corner
            content.cubic_to(
                x + w - r + c, y + h,      // control point 1
                x + w, y + h - r + c,      // control point 2
                x + w, y + h - r,          // end point
            );

            // Right edge (top to bottom)
            content.line_to(x + w, y + r);

            // Bottom-right corner
            content.cubic_to(
                x + w, y + r - c,          // control point 1
                x + w - r + c, y,          // control point 2
                x + w - r, y,              // end point
            );

            // Bottom edge (right to left)
            content.line_to(x + r, y);

            // Bottom-left corner
            content.cubic_to(
                x + r - c, y,              // control point 1
                x, y + r - c,              // control point 2
                x, y + r,                  // end point
            );

            // Left edge (bottom to top)
            content.line_to(x, y + h - r);

            // Top-left corner
            content.cubic_to(
                x, y + h - r + c,          // control point 1
                x + r - c, y + h,          // control point 2
                x + r, y + h,              // end point
            );

            content.close_path();
        }
    }

    fn render_line(
        &self,
        content: &mut Content,
        line: &LineElement,
        page_height: f32,
        alpha_states: &BTreeMap<u8, Ref>,
    ) {
        // Save state to isolate graphics state changes
        content.save_state();

        // Convert to PDF coordinates
        let pdf_y1 = page_height - line.y1;
        let pdf_y2 = page_height - line.y2;

        if line.color.a != 255 {
            let alpha_name = self.get_alpha_state_name(line.color.a, alpha_states);
            content.set_parameters(Name(alpha_name.as_bytes()));
        }

        let (r, g, b) = line.color.to_rgb_floats();
        content.set_stroke_rgb(r, g, b);
        content.set_line_width(line.stroke);
        content.move_to(line.x1, pdf_y1);
        content.line_to(line.x2, pdf_y2);
        content.stroke();

        content.restore_state();
    }

    fn render_image(
        &self,
        content: &mut Content,
        img: &ImageElement,
        page_height: f32,
    ) -> Result<()> {
        // Save graphics state
        content.save_state();

        // Get the loaded image to determine source dimensions
        let loaded = self.resources.get_image(&img.image_ref)?;
        let (src_w, src_h) = loaded.dimensions();

        // Compute final render dimensions
        let (final_w, final_h) = Self::compute_image_dimensions(src_w, src_h, img.w, img.h);

        // Apply alignment offset
        // - left: x is left edge (no offset)
        // - center: x is center, offset by -w/2
        // - right: x is right edge, offset by -w
        let x_offset = match img.align {
            TextAlign::Left => 0.0,
            TextAlign::Center => -final_w / 2.0,
            TextAlign::Right => -final_w,
        };
        let render_x = img.x + x_offset;

        // Convert to PDF coordinates (y is top edge, PDF uses bottom-left origin)
        let pdf_y = page_height - img.y - final_h;

        // Transform and draw - both SVG and raster use same positioning logic
        let xobject_name = match loaded {
            LoadedImage::Svg { width, height, .. } => {
                // SVG Form XObjects use native BBox coordinates, scale to target size
                let scale_x = final_w / width;
                let scale_y = final_h / height;
                content.transform([scale_x, 0.0, 0.0, scale_y, render_x, pdf_y]);
                // SVGs use original name (vector, no per-size variants)
                img.image_ref.clone()
            }
            LoadedImage::Raster { .. } => {
                // Raster images are in unit coordinates (0-1), scale by target size
                content.transform([final_w, 0.0, 0.0, final_h, render_x, pdf_y]);
                // Raster images use size-specific key (each size embedded at 300 DPI)
                Self::image_size_key(&img.image_ref, final_w, final_h)
            }
        };

        // Draw image XObject
        content.x_object(Name(xobject_name.as_bytes()));

        // Restore graphics state
        content.restore_state();

        Ok(())
    }

    fn render_barcode(
        &self,
        content: &mut Content,
        barcode: &BarcodeElement,
        page_height: f32,
        font_embedders: &BTreeMap<String, FontEmbedder>,
        alias_to_ps: &BTreeMap<String, String>,
        _alpha_states: &BTreeMap<u8, Ref>,
    ) -> Result<()> {
        use crate::types::BarcodeKind;
        use rubar_core::{encode_code128, gs1, Code128Symbol};

        // Save state to isolate graphics state changes
        content.save_state();

        if barcode.kind == BarcodeKind::UpcA {
            self.render_upc_a(content, barcode, page_height, alias_to_ps)?;
            let _ = font_embedders;
            content.restore_state();
            return Ok(());
        }

        let (symbols, human_readable_text) = match barcode.kind {
            BarcodeKind::Code128 | BarcodeKind::UpcA => {
                // Plain Code 128: a single Data symbol is enough — with no start
                // symbol specified, rubar_core::encode_code128 plans a minimal
                // A/B/C encoding, packing digit runs into Code C.
                (
                    vec![Code128Symbol::Data(barcode.value.clone())],
                    barcode.value.clone(),
                )
            }
            BarcodeKind::Gs1_128 => {
                let fields = gs1::parse(&barcode.value)
                    .map_err(|e| RupdfError::InvalidBarcode {
                        value: barcode.value.clone(),
                        reason: e.to_string(),
                    })?;
                (gs1::to_symbols(&fields), gs1::format_human_readable(&fields))
            }
        };

        let geometry = encode_code128(&symbols).map_err(|e| RupdfError::InvalidBarcode {
            value: barcode.value.clone(),
            reason: e.to_string(),
        })?;

        // Calculate bar dimensions
        let bar_height = if barcode.human_readable {
            barcode.h - barcode.font_size - 4.0 // Leave space for text
        } else {
            barcode.h
        };

        let module_width = barcode.w / geometry.total_modules as f32;

        // Convert y to PDF coordinates
        let bar_top_y = page_height - barcode.y;
        let bar_bottom_y = bar_top_y - bar_height;

        // Draw bars
        content.set_fill_rgb(0.0, 0.0, 0.0);

        for bar in &geometry.bars {
            let x = barcode.x + bar.x as f32 * module_width;
            let width = bar.width as f32 * module_width;
            content.rect(x, bar_bottom_y, width, bar_height);
            content.fill_nonzero();
        }

        // Draw human readable text
        if barcode.human_readable {
            let font = self.resources.get_font(&barcode.font)?;
            let ascender_pts = font.ascender_pts(barcode.font_size);
            let text_y = bar_bottom_y - 2.0 - ascender_pts;
            self.draw_barcode_text(
                content,
                barcode,
                alias_to_ps,
                &human_readable_text,
                TextAlign::Center,
                barcode.x + barcode.w / 2.0,
                text_y,
            )?;
        }

        // Silence unused-parameter warning when human_readable is false.
        let _ = font_embedders;

        content.restore_state();

        Ok(())
    }

    /// UPC-A: the 95-module symbol across `w`, from rubar_core.
    ///
    /// With human-readable text, as printed on retail packaging: the guard
    /// bars and the bars of the first and last digit run down into the
    /// digits' band, digits 2-6 and 7-11 sit centred under each half, and
    /// the first and last digit sit outside the bars, one module clear of
    /// them. Those two are drawn left of `x` and right of `x + w`, in the
    /// quiet zone the symbol needs anyway.
    fn render_upc_a(
        &self,
        content: &mut Content,
        barcode: &BarcodeElement,
        page_height: f32,
        alias_to_ps: &BTreeMap<String, String>,
    ) -> Result<()> {
        let digits = upc_a_digits(&barcode.value)?;
        let geometry = rubar_core::encode_upc_a(&digits).map_err(|e| {
            RupdfError::InvalidBarcode {
                value: barcode.value.clone(),
                reason: e.to_string(),
            }
        })?;
        let module = barcode.w / geometry.total_modules as f32;
        let top_y = page_height - barcode.y;

        let (bar_height, long_bar_height) = if barcode.human_readable {
            let short = barcode.h - barcode.font_size - 4.0;
            // GS1: the long bars extend five modules past the others, but
            // never past the element.
            (short, (short + 5.0 * module).min(barcode.h))
        } else {
            (barcode.h, barcode.h)
        };
        if bar_height <= 0.0 {
            return Err(RupdfError::InvalidBarcode {
                value: barcode.value.clone(),
                reason: format!(
                    "h {} leaves no room for the bars under a {}pt human-readable line",
                    barcode.h, barcode.font_size
                ),
            });
        }

        content.set_fill_rgb(0.0, 0.0, 0.0);
        for bar in &geometry.bars {
            let height = if barcode.human_readable && upc_a_long_bar(bar.x) {
                long_bar_height
            } else {
                bar_height
            };
            content.rect(
                barcode.x + bar.x as f32 * module,
                top_y - height,
                bar.width as f32 * module,
                height,
            );
            content.fill_nonzero();
        }

        if barcode.human_readable {
            let font = self.resources.get_font(&barcode.font)?;
            let text_y = top_y - bar_height - 2.0 - font.ascender_pts(barcode.font_size);
            let pieces = [
                (&digits[0..1], TextAlign::Right, barcode.x - module),
                (&digits[1..6], TextAlign::Center, barcode.x + 27.5 * module),
                (&digits[6..11], TextAlign::Center, barcode.x + 67.5 * module),
                (&digits[11..12], TextAlign::Left, barcode.x + barcode.w + module),
            ];
            for (text, align, anchor_x) in pieces {
                self.draw_barcode_text(content, barcode, alias_to_ps, text, align, anchor_x, text_y)?;
            }
        }
        Ok(())
    }

    /// Draw one line of a barcode's human-readable text in its font,
    /// `align`ed on `anchor_x`, with its baseline at `baseline_y`.
    fn draw_barcode_text(
        &self,
        content: &mut Content,
        barcode: &BarcodeElement,
        alias_to_ps: &BTreeMap<String, String>,
        text: &str,
        align: TextAlign,
        anchor_x: f32,
        baseline_y: f32,
    ) -> Result<()> {
        let font = self.resources.get_font(&barcode.font)?;
        let ps_name = alias_to_ps
            .get(&barcode.font)
            .expect("barcode font alias was collected in first pass");
        let chain_refs: Vec<&LoadedFont> = vec![font];
        let chain_names: Vec<&str> = vec![barcode.font.as_str()];
        let resolved = runs::resolve(text, &chain_refs, &chain_names, MissingGlyphPolicy::Drop)?;
        let width = runs::measure(&resolved, &chain_refs, barcode.font_size);
        let x = match align {
            TextAlign::Left => anchor_x,
            TextAlign::Center => anchor_x - width / 2.0,
            TextAlign::Right => anchor_x - width,
        };
        content.begin_text();
        content.set_font(Name(ps_name.as_bytes()), barcode.font_size);
        content.next_line(x, baseline_y);
        for run in runs::group_runs(&resolved, &chain_names) {
            let bytes = encode_glyphs(&run.glyphs);
            content.show(Str(&bytes));
        }
        content.end_text();
        Ok(())
    }

    fn render_qrcode(
        &self,
        content: &mut Content,
        qr: &QRCodeElement,
        page_height: f32,
        alpha_states: &BTreeMap<u8, Ref>,
    ) -> Result<()> {
        use rubar_core::encode_qr;

        let geometry = encode_qr(&qr.value).map_err(|e| RupdfError::InvalidBarcode {
            value: qr.value.clone(),
            reason: e.to_string(),
        })?;

        self.render_matrix(
            content,
            &geometry,
            qr.x,
            qr.y,
            qr.size,
            &qr.color,
            &qr.background,
            page_height,
            alpha_states,
        );
        Ok(())
    }

    fn render_datamatrix(
        &self,
        content: &mut Content,
        dm: &DataMatrixElement,
        page_height: f32,
        alpha_states: &BTreeMap<u8, Ref>,
    ) -> Result<()> {
        use rubar_core::{encode_datamatrix, gs1};

        let payload = match dm.kind {
            DataMatrixKind::Plain => dm.value.as_bytes().to_vec(),
            DataMatrixKind::Gs1 => {
                let fields = gs1::parse(&dm.value).map_err(|e| RupdfError::InvalidBarcode {
                    value: dm.value.clone(),
                    reason: e.to_string(),
                })?;
                gs1::to_datamatrix_bytes(&fields)
            }
        };
        let is_gs1 = matches!(dm.kind, DataMatrixKind::Gs1);
        let shape = rubar_core::DataMatrixShape::from(dm.shape);

        let geometry = encode_datamatrix(&payload, is_gs1, shape).map_err(|e| {
            RupdfError::InvalidBarcode {
                value: dm.value.clone(),
                reason: e.to_string(),
            }
        })?;

        self.render_matrix(
            content,
            &geometry,
            dm.x,
            dm.y,
            dm.size,
            &dm.color,
            &dm.background,
            page_height,
            alpha_states,
        );
        Ok(())
    }

    /// Shared drawing logic for matrix symbologies (QR, Data Matrix).
    ///
    /// `size` is the bounding-box dimension. For square matrices the result
    /// is a `size × size` block. For rectangular matrices (Data Matrix can be
    /// e.g. 16×36) the longer axis fills `size` and modules stay square.
    #[allow(clippy::too_many_arguments)]
    fn render_matrix(
        &self,
        content: &mut Content,
        geometry: &rubar_core::MatrixGeometry,
        x: f32,
        y: f32,
        size: f32,
        color: &Color,
        background: &Color,
        page_height: f32,
        alpha_states: &BTreeMap<u8, Ref>,
    ) {
        content.save_state();

        if geometry.width == 0 || geometry.height == 0 {
            content.restore_state();
            return;
        }

        // Module size keeps cells square; the longer axis fills `size`.
        let module_size = size / geometry.width.max(geometry.height) as f32;
        let rendered_w = geometry.width as f32 * module_size;
        let rendered_h = geometry.height as f32 * module_size;

        let top_y = page_height - y;

        // Background fill (uses the bounding box, not the rendered rect)
        if background.r != 255 || background.g != 255 || background.b != 255 {
            if background.a != 255 {
                let alpha_name = self.get_alpha_state_name(background.a, alpha_states);
                content.set_parameters(Name(alpha_name.as_bytes()));
            }
            let (r, g, b) = background.to_rgb_floats();
            content.set_fill_rgb(r, g, b);
            content.rect(x, top_y - rendered_h, rendered_w, rendered_h);
            content.fill_nonzero();
        }

        // Foreground modules
        if color.a != 255 {
            let alpha_name = self.get_alpha_state_name(color.a, alpha_states);
            content.set_parameters(Name(alpha_name.as_bytes()));
        }
        let (r, g, b) = color.to_rgb_floats();
        content.set_fill_rgb(r, g, b);

        for (row, line) in geometry.modules.iter().enumerate() {
            for (col, &dark) in line.iter().enumerate() {
                if dark {
                    let mx = x + col as f32 * module_size;
                    let my = top_y - (row + 1) as f32 * module_size;
                    content.rect(mx, my, module_size, module_size);
                }
            }
        }
        content.fill_nonzero();

        content.restore_state();
    }

    fn write_image(&self, pdf: &mut Pdf, image_ref: Ref, loaded: &LoadedImage, name: &str, max_size_pts: (f32, f32)) -> Result<()> {
        match loaded {
            LoadedImage::Svg { tree, .. } => {
                crate::elements::svg::write_svg_form(pdf, image_ref, tree, name)
            }
            LoadedImage::Raster { data, .. } => {
                self.write_raster_image(pdf, image_ref, data, name, max_size_pts)
            }
        }
    }

    fn write_raster_image(&self, pdf: &mut Pdf, image_ref: Ref, data: &[u8], name: &str, max_size_pts: (f32, f32)) -> Result<()> {
        // Decode image
        let img = image::load_from_memory(data).map_err(|e| {
            RupdfError::InvalidImage(name.to_string(), format!("Failed to decode: {}", e))
        })?;

        // Convert to RGB, flattening alpha against white background
        let rgb = Self::flatten_alpha_to_white(&img);
        let src_width = rgb.width();
        let src_height = rgb.height();

        // Calculate target dimensions for 300 DPI
        // max_size_pts is in points (72 points per inch)
        // target_pixels = (points / 72) * 300
        let target_dpi = 300.0;
        let target_width = ((max_size_pts.0 / 72.0) * target_dpi).ceil() as u32;
        let target_height = ((max_size_pts.1 / 72.0) * target_dpi).ceil() as u32;

        // Only downscale if source is larger than target
        let (final_img, final_width, final_height) = if src_width > target_width || src_height > target_height {
            // Calculate scale to fit within target bounds while preserving aspect ratio
            let scale_x = target_width as f32 / src_width as f32;
            let scale_y = target_height as f32 / src_height as f32;
            let scale = scale_x.min(scale_y).min(1.0); // Never upscale

            let new_width = (src_width as f32 * scale).round() as u32;
            let new_height = (src_height as f32 * scale).round() as u32;

            // Use Lanczos3 for high-quality downscaling
            let resized = image::imageops::resize(
                &rgb,
                new_width,
                new_height,
                image::imageops::FilterType::Lanczos3,
            );
            (resized, new_width, new_height)
        } else {
            (rgb, src_width, src_height)
        };

        // Encode as JPEG with 85% quality
        let mut jpeg_data = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_data, 85);
        encoder.encode(&final_img, final_width, final_height, image::ColorType::Rgb8).map_err(|e| {
            RupdfError::InvalidImage(name.to_string(), format!("Failed to encode JPEG: {}", e))
        })?;

        // Write image XObject
        let mut image = pdf.image_xobject(image_ref, &jpeg_data);
        image.filter(Filter::DctDecode);
        image.width(final_width as i32);
        image.height(final_height as i32);
        image.color_space().device_rgb();
        image.bits_per_component(8);
        image.finish();

        Ok(())
    }

    /// Compute final image dimensions from source size and optional target size
    /// - If both w and h provided: use exact dimensions (may stretch)
    /// - If only w provided: scale height to preserve aspect ratio
    /// - If only h provided: scale width to preserve aspect ratio
    /// - If neither provided: use source dimensions
    fn compute_image_dimensions(src_w: f32, src_h: f32, w: Option<f32>, h: Option<f32>) -> (f32, f32) {
        match (w, h) {
            (Some(w), Some(h)) => (w, h),
            (Some(w), None) => {
                let aspect = src_h / src_w;
                (w, w * aspect)
            }
            (None, Some(h)) => {
                let aspect = src_w / src_h;
                (h * aspect, h)
            }
            (None, None) => (src_w, src_h),
        }
    }

    /// Generate a unique key for an image at a specific display size
    /// Used to embed raster images at exactly 300 DPI for each usage
    fn image_size_key(image_ref: &str, w: f32, h: f32) -> String {
        // Round to avoid floating point comparison issues
        format!("{}_{:.0}x{:.0}", image_ref, w, h)
    }

    /// Flatten alpha channel against white background
    /// This properly composites transparent pixels instead of just discarding alpha
    fn flatten_alpha_to_white(img: &image::DynamicImage) -> image::RgbImage {
        let rgba = img.to_rgba8();
        let (width, height) = rgba.dimensions();
        let mut rgb = image::RgbImage::new(width, height);

        for (x, y, pixel) in rgba.enumerate_pixels() {
            let alpha = pixel[3] as f32 / 255.0;
            // Composite: result = foreground * alpha + background * (1 - alpha)
            // With white background (255, 255, 255)
            let r = (pixel[0] as f32 * alpha + 255.0 * (1.0 - alpha)) as u8;
            let g = (pixel[1] as f32 * alpha + 255.0 * (1.0 - alpha)) as u8;
            let b = (pixel[2] as f32 * alpha + 255.0 * (1.0 - alpha)) as u8;
            rgb.put_pixel(x, y, image::Rgb([r, g, b]));
        }
        rgb
    }
}

/// Parse a date string into a PDF Date.
/// Supports ISO 8601 formats: "YYYY-MM-DD", "YYYY-MM-DDTHH:MM:SS", "YYYY-MM-DDTHH:MM:SSZ",
/// "YYYY-MM-DDTHH:MM:SS+HH:MM" or "-HH:MM"
fn parse_pdf_date(s: &str) -> Option<Date> {
    let s = s.trim();
    if s.len() < 10 {
        return None;
    }

    // Parse date part: YYYY-MM-DD
    let year: u16 = s.get(0..4)?.parse().ok()?;
    if s.as_bytes().get(4) != Some(&b'-') {
        return None;
    }
    let month: u8 = s.get(5..7)?.parse().ok()?;
    if s.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    let day: u8 = s.get(8..10)?.parse().ok()?;

    // Check for time part
    if s.len() == 10 {
        return Some(Date::new(year).month(month).day(day));
    }

    // Expect 'T' separator
    if s.as_bytes().get(10) != Some(&b'T') {
        return None;
    }

    if s.len() < 19 {
        return None;
    }

    // Parse time: HH:MM:SS
    let hour: u8 = s.get(11..13)?.parse().ok()?;
    if s.as_bytes().get(13) != Some(&b':') {
        return None;
    }
    let minute: u8 = s.get(14..16)?.parse().ok()?;
    if s.as_bytes().get(16) != Some(&b':') {
        return None;
    }
    let second: u8 = s.get(17..19)?.parse().ok()?;

    let mut date = Date::new(year)
        .month(month)
        .day(day)
        .hour(hour)
        .minute(minute)
        .second(second);

    // Check for timezone
    if s.len() == 19 {
        return Some(date);
    }

    let tz_part = &s[19..];
    if tz_part == "Z" {
        date = date.utc_offset_hour(0).utc_offset_minute(0);
    } else if tz_part.len() == 6 && (tz_part.starts_with('+') || tz_part.starts_with('-')) {
        let sign: i8 = if tz_part.starts_with('-') { -1 } else { 1 };
        let tz_hour: i8 = tz_part.get(1..3)?.parse::<i8>().ok()? * sign;
        let tz_min: u8 = tz_part.get(4..6)?.parse().ok()?;
        date = date.utc_offset_hour(tz_hour).utc_offset_minute(tz_min);
    }

    Some(date)
}

/// The 12 digits a UPC-A element encodes: its value, with the check digit
/// appended when 11 digits were given. A wrong check digit on a 12-digit
/// value is left for rubar_core to refuse.
pub(crate) fn upc_a_digits(value: &str) -> Result<String> {
    let invalid = |reason: &str| RupdfError::InvalidBarcode {
        value: value.to_string(),
        reason: reason.to_string(),
    };
    if !value.chars().all(|c| c.is_ascii_digit()) {
        return Err(invalid("UPC-A encodes digits only"));
    }
    match value.len() {
        12 => Ok(value.to_string()),
        11 => {
            let digits: Vec<u32> = value.chars().map(|c| c.to_digit(10).unwrap()).collect();
            let odd: u32 = digits.iter().step_by(2).sum();
            let even: u32 = digits.iter().skip(1).step_by(2).sum();
            let check = (10 - (odd * 3 + even) % 10) % 10;
            Ok(format!("{value}{check}"))
        }
        _ => Err(invalid("UPC-A takes 11 digits, or 12 with the check digit")),
    }
}

/// Whether the UPC-A bar starting at `module` runs down into the digits'
/// band: the three guards, and the bars of the first and last digit.
fn upc_a_long_bar(module: u32) -> bool {
    module < 10 || (45..50).contains(&module) || module >= 85
}

// SPDX-License-Identifier: GPL-3.0-or-later
use crate::decode::Image;
use resvg::{tiny_skia, usvg};
use std::{collections::HashMap, fs::File, io::Read, path::Path};

const MAX_BYTES: usize = 1 << 20;
const MAX_NODES: u32 = 4096;
const MAX_DEPTH: usize = 8;
const MAX_EDGE: u32 = 2048;
const MAX_LAYER_PIXELS: f64 = 16_777_216.0;

pub(crate) fn load(path: &Path) -> Result<Image, String> {
    let file = File::open(path).map_err(|e| format!("Cannot open SVG: {e}"))?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err("SVG path is not a regular file.".into());
    }
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read SVG: {e}"))?;
    render(&bytes)
}

fn render(bytes: &[u8]) -> Result<Image, String> {
    if bytes.len() > MAX_BYTES {
        return Err("SVG exceeds the 1 MiB input limit.".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "SVG must be UTF-8 XML.")?;
    let doc = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            nodes_limit: MAX_NODES,
            ..Default::default()
        },
    )
    .map_err(|e| format!("Cannot parse SVG: {e}"))?;
    let mut stylesheet_bytes = 0usize;
    let mut ids = HashMap::new();
    let mut expanded_nodes = MAX_NODES as usize;
    let mut expanded_bytes = MAX_BYTES;
    for node in doc.descendants().filter(roxmltree::Node::is_element) {
        if let Some(id) = node.attribute("id")
            && ids.insert(id, node).is_some()
        {
            return Err("SVG contains duplicate element IDs.".into());
        }
    }
    for node in doc.descendants().filter(roxmltree::Node::is_element) {
        if node
            .ancestors()
            .filter(roxmltree::Node::is_element)
            .nth(MAX_DEPTH)
            .is_some()
        {
            return Err("SVG exceeds the element nesting limit.".into());
        }
        let name = node.tag_name().name();
        // Repeated references can expand an XML tree before rasterisation;
        // layers, patterns and filters can allocate independent surfaces.
        if matches!(name, "marker" | "pattern" | "filter" | "mask" | "clipPath") {
            return Err(format!("SVG uses an unsupported <{name}> element."));
        }
        if name == "use" {
            let mut found = false;
            for href in node.attributes().filter(|attr| attr.name() == "href") {
                let target = href
                    .value()
                    .strip_prefix('#')
                    .and_then(|id| ids.get(id).copied())
                    .ok_or("SVG reuse requires a local element reference.")?;
                found = true;
                expanded_bytes = expanded_bytes
                    .checked_sub(target.range().len())
                    .ok_or("SVG exceeds the expanded source budget.")?;
                for child in target.descendants().filter(roxmltree::Node::is_element) {
                    if child.tag_name().name() == "use" {
                        return Err("Nested SVG reuse is not supported.".into());
                    }
                    expanded_nodes = expanded_nodes
                        .checked_sub(1)
                        .ok_or("SVG exceeds the expanded element budget.")?;
                }
            }
            if !found {
                return Err("SVG reuse requires an element reference.".into());
            }
        }
        if name == "style" {
            stylesheet_bytes += node.text().map_or(0, str::len);
            if stylesheet_bytes > 8192 {
                return Err("SVG exceeds the stylesheet limit.".into());
            }
        }
        if matches!(name, "linearGradient" | "radialGradient")
            && node.attributes().any(|attr| attr.name() == "href")
        {
            return Err("SVG gradient references are not supported.".into());
        }
    }
    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree =
        usvg::Tree::from_xmltree(&doc, &options).map_err(|e| format!("Cannot decode SVG: {e}"))?;
    if tree.root().children().is_empty() {
        return Err("SVG has no supported vector content.".into());
    }
    let size = tree.size();
    let original = (size.width().round() as u32, size.height().round() as u32);
    let scale = (MAX_EDGE as f32 / size.width().max(size.height())).min(1.0);
    let width = (size.width() * scale).round().clamp(1.0, MAX_EDGE as f32) as u32;
    let height = (size.height() * scale).round().clamp(1.0, MAX_EDGE as f32) as u32;
    let mut remaining = MAX_LAYER_PIXELS;
    if !tree.filters().is_empty() || !layers_fit(tree.root(), f64::from(scale), &mut remaining) {
        return Err("SVG exceeds the render layer budget or uses a filter.".into());
    }
    let mut pixmap = tiny_skia::Pixmap::new(width, height).ok_or("Cannot allocate SVG preview.")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut pixels = pixmap.take();
    // tiny-skia returns premultiplied RGBA; the Windows presenter takes PBGRA.
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(Image {
        pixels,
        width,
        height,
        original: (original.0.max(1), original.1.max(1)),
        animation: None,
    })
}

fn layers_fit(group: &usvg::Group, scale: f64, remaining: &mut f64) -> bool {
    if group.should_isolate() {
        let bounds = group.abs_layer_bounding_box();
        let w = (f64::from(bounds.width()) * scale).ceil() + 4.0;
        let h = (f64::from(bounds.height()) * scale).ceil() + 4.0;
        let x = f64::from(bounds.x()) * scale;
        let y = f64::from(bounds.y()) * scale;
        *remaining -= w * h;
        if !(*remaining >= 0.0 && x.abs() <= 1_000_000.0 && y.abs() <= 1_000_000.0) {
            return false;
        }
    }
    group.children().iter().all(|node| match node {
        usvg::Node::Group(child) => layers_fit(child, scale, remaining),
        _ => true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rasterises_premultiplied_vector_pixels_without_external_images() {
        let image = render(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="1">
            <rect width="1" height="1" fill="red" fill-opacity=".5"/>
            <image href="http://127.0.0.1:1/image.png" width="2" height="1"/>
            <script>throw 1;</script>
        </svg>"#,
        )
        .unwrap();
        assert_eq!(image.size(), (2, 1));
        assert_eq!(image.pixels, [0, 0, 128, 128, 0, 0, 0, 0]);
    }

    #[test]
    fn reusable_gradient_artwork_renders_at_each_instance() {
        let image = render(include_bytes!("../tests/fixtures/reusable-logo.svg")).unwrap();
        let pixel = |x: usize, y: usize| &image.pixels[(y * 96 + x) * 4..][..4];
        assert_eq!(pixel(0, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(21, 16), pixel(69, 16));
        assert!(pixel(21, 16)[2] > pixel(21, 16)[0]);
        assert!(pixel(26, 39)[0] > pixel(26, 39)[2]);
        assert_eq!(pixel(21, 16)[3], 191);
    }

    #[test]
    fn large_viewport_is_scaled_and_amplified_input_is_rejected() {
        let large = br#"<svg xmlns="http://www.w3.org/2000/svg" width="4096" height="2"><rect width="4096" height="2" fill="blue"/></svg>"#;
        let image = render(large).unwrap();
        assert_eq!(image.original, (4096, 2));
        assert_eq!(image.size(), (2048, 1));
        assert!(
            image
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == [255, 0, 0, 255])
        );
        assert!(render(br#"<!DOCTYPE svg [<!ENTITY p SYSTEM 'file:///no'>]><svg xmlns="http://www.w3.org/2000/svg">&p;</svg>"#).is_err());
        assert!(render(br##"<svg xmlns="http://www.w3.org/2000/svg"><use href="#recursive" id="recursive"/></svg>"##).is_err());
    }
}

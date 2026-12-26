//! The demo's camera: drives the real client through the headless test
//! harness and records what it draws as an animated GIF.
//!
//! Every simulated key goes through [`TestApp::key_with`] -- real event
//! handling, real rendering, real backend threads -- and the resulting
//! terminal buffer is rendered to SVG by the harness, rasterised with resvg,
//! and appended with the delay the script asked for.  Identical consecutive
//! frames are merged, and every frame after the first encodes only the
//! rectangle of pixels that actually changed, which is what keeps a
//! minute-long recording down to a couple of hundred kilobytes.
//!
//! Set `ELMA_DEMO_FRAMES=<dir>` to additionally dump every frame as a PNG,
//! which is how one debugs a script that ends up showing the wrong thing.
//!
//! [`Recorder::still`] saves the frame on screen as a standalone PNG -- the
//! README's screenshots, at [`STILL_SCALE`] times the GIF's resolution, and the
//! pictures of the themes.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyModifiers};
use gif::{DisposalMethod, Encoder, Frame, Repeat};
use resvg::{tiny_skia, usvg};

use crate::test_harness::{CellMetrics, TerminalTheme, TestApp};

/// Tighter rows than the snapshot default: 18px is DejaVu Sans Mono's natural
/// line height at 16px, so the box-drawing characters of the compose dialog
/// connect cleanly across rows instead of leaving gaps.
const METRICS: CellMetrics = CellMetrics {
    width: 10,
    height: 18,
    baseline: 14,
};

/// The terminal the recording is of.  Both halves of every snapshot are
/// checked either way; this only decides which one the README shows.
pub const THEME: TerminalTheme = TerminalTheme::Light;

/// How much larger than the GIF a still is rendered: the SVG is resolution
/// independent, and a screenshot is looked at closer than an animation.
pub const STILL_SCALE: f32 = 2.0;

/// The monospace families the harness's SVG asks for, in the order it asks.
/// The first one installed is what the recording is set in, so a machine
/// without DejaVu still gets a grid rather than a proportional fallback.
const FONT_FAMILIES: [&str; 3] = ["DejaVu Sans Mono", "Menlo", "Consolas"];

struct RecordedFrame {
    rgba: Vec<u8>,
    delay: u32,
}

/// A scripted Elma session on its way to becoming a GIF.
pub struct Recorder {
    app: TestApp,
    theme: TerminalTheme,
    options: usvg::Options<'static>,
    frames: Vec<RecordedFrame>,
    width: u16,
    height: u16,
    dump_dir: Option<PathBuf>,
}

impl Recorder {
    /// Start recording `app` on a terminal with `theme`, capturing the frame it is
    /// showing now.
    pub fn start(app: TestApp, theme: TerminalTheme) -> Self {
        let mut options = usvg::Options::default();
        let fontdb = options.fontdb_mut();
        fontdb.load_system_fonts();
        let installed = FONT_FAMILIES.into_iter().find(|wanted| {
            fontdb
                .faces()
                .any(|face| face.families.iter().any(|(name, _)| name == wanted))
        });
        match installed {
            Some(family) => fontdb.set_monospace_family(family),
            None => eprintln!(
                "warning: none of {FONT_FAMILIES:?} is installed; \
                 the recording will use whatever font resvg falls back to"
            ),
        }

        let dump_dir = std::env::var_os("ELMA_DEMO_FRAMES").map(PathBuf::from);
        if let Some(dir) = &dump_dir {
            fs::create_dir_all(dir).expect("create frame dump directory");
        }

        let mut recorder = Self {
            app,
            theme,
            options,
            frames: Vec::new(),
            width: 0,
            height: 0,
            dump_dir,
        };
        recorder.capture(0);
        recorder
    }

    /// Feed one key press through the real event handling and capture the
    /// resulting frame.
    pub fn press(&mut self, code: KeyCode, modifiers: KeyModifiers, delay: u32) {
        self.app.key_with(code, modifiers);
        self.capture(delay);
    }

    /// Extend the time the current frame stays on screen by `cs` (10ms units,
    /// the GIF delay unit).
    pub fn hold(&mut self, cs: u32) {
        if let Some(last) = self.frames.last_mut() {
            last.delay += cs;
        }
    }

    /// The frame's text, one string per terminal row.
    pub fn screen(&self) -> Vec<String> {
        self.app.buffer_lines()
    }

    /// Save the frame on screen as a PNG at `path`, rendered at `scale` times the
    /// GIF's resolution.
    pub fn still(&mut self, path: &Path, scale: f32) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)
                .with_context(|| format!("failed to create {}", dir.display()))?;
        }
        self.render(scale)
            .save_png(path)
            .with_context(|| format!("failed to write {}", path.display()))?;
        println!("{}", path.display());
        Ok(())
    }

    /// Encode everything captured so far into a GIF at `path`.
    pub fn finish(self, path: &Path) -> Result<()> {
        encode_gif(path, &self.frames, self.width, self.height)
            .with_context(|| format!("failed to write {}", path.display()))?;

        let seconds = self.frames.iter().map(|frame| frame.delay).sum::<u32>() as f32 / 100.0;
        let bytes = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        println!(
            "{}: {} frames, {seconds:.1}s, {}K",
            path.display(),
            self.frames.len(),
            bytes.div_ceil(1024),
        );
        Ok(())
    }

    /// Rasterise the current frame and append it, or -- when nothing visible
    /// changed -- extend the previous frame's delay instead.
    fn capture(&mut self, delay: u32) {
        let pixmap = self.render(1.0);
        let size = tiny_skia::IntSize::from_wh(pixmap.width(), pixmap.height())
            .expect("nonzero frame size");

        // The SVG paints an opaque background, so every pixel is opaque and the
        // premultiplied buffer equals straight RGBA.
        let rgba = pixmap.take();
        (self.width, self.height) = (size.width() as u16, size.height() as u16);

        if let Some(last) = self.frames.last_mut()
            && last.rgba == rgba
        {
            last.delay += delay;
            return;
        }

        if let Some(dir) = &self.dump_dir {
            let pixmap = tiny_skia::Pixmap::from_vec(rgba.clone(), size).expect("frame size");
            let path = dir.join(format!("frame-{:04}.png", self.frames.len()));
            pixmap.save_png(path).expect("dump frame PNG");
        }

        self.frames.push(RecordedFrame { rgba, delay });
    }

    /// Rasterise the frame on screen, `scale` times the size of its SVG.
    fn render(&mut self, scale: f32) -> tiny_skia::Pixmap {
        let svg = self.app.svg_with(METRICS, self.theme);
        let tree = usvg::Tree::from_str(&svg, &self.options).expect("harness SVG parses");
        let size = tree
            .size()
            .to_int_size()
            .scale_by(scale)
            .expect("nonzero frame size");
        let mut pixmap =
            tiny_skia::Pixmap::new(size.width(), size.height()).expect("nonzero frame size");
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap.as_mut(),
        );
        pixmap
    }
}

fn encode_gif(path: &Path, frames: &[RecordedFrame], width: u16, height: u16) -> Result<()> {
    if frames.is_empty() {
        bail!("no frames recorded");
    }
    let file = BufWriter::new(File::create(path)?);
    let mut encoder = Encoder::new(file, width, height, &[])?;
    encoder.set_repeat(Repeat::Infinite)?;

    let mut previous: Option<&RecordedFrame> = None;
    for frame in frames {
        // The first frame ships whole; later ones only the changed rectangle.
        let region = match previous {
            None => Region {
                left: 0,
                top: 0,
                width,
                height,
            },
            Some(prev) => changed_region(&prev.rgba, &frame.rgba, width)
                // Equal frames are merged during capture; keep a 1x1 patch as a
                // fallback so the delay still gets encoded.
                .unwrap_or(Region {
                    left: 0,
                    top: 0,
                    width: 1,
                    height: 1,
                }),
        };
        let previous_rgba = previous.map(|prev| prev.rgba.as_slice());
        encoder.write_frame(&gif_frame(
            &frame.rgba,
            previous_rgba,
            width,
            &region,
            frame.delay,
        ))?;
        previous = Some(frame);
    }
    Ok(())
}

/// A rectangle of cropped pixels, in whole-frame coordinates.
struct Region {
    left: u16,
    top: u16,
    width: u16,
    height: u16,
}

/// The bounding box of all pixels that differ between two frames.
fn changed_region(a: &[u8], b: &[u8], width: u16) -> Option<Region> {
    let stride = width as usize * 4;
    let (mut top, mut bottom) = (None, 0);
    for (y, (row_a, row_b)) in a
        .chunks_exact(stride)
        .zip(b.chunks_exact(stride))
        .enumerate()
    {
        if row_a != row_b {
            top.get_or_insert(y);
            bottom = y;
        }
    }
    let top = top?;

    let (mut left, mut right) = (width as usize - 1, 0);
    for y in top..=bottom {
        let row_a = &a[y * stride..(y + 1) * stride];
        let row_b = &b[y * stride..(y + 1) * stride];
        for x in 0..width as usize {
            if row_a[x * 4..x * 4 + 4] != row_b[x * 4..x * 4 + 4] {
                left = left.min(x);
                right = right.max(x);
            }
        }
    }

    Some(Region {
        left: left as u16,
        top: top as u16,
        width: (right - left + 1) as u16,
        height: (bottom - top + 1) as u16,
    })
}

fn gif_frame(
    rgba: &[u8],
    previous: Option<&[u8]>,
    width: u16,
    region: &Region,
    delay: u32,
) -> Frame<'static> {
    let stride = width as usize * 4;
    let crop = |buffer: &[u8]| {
        let mut cropped = Vec::with_capacity(region.width as usize * region.height as usize * 4);
        for y in region.top..region.top + region.height {
            let start = y as usize * stride + region.left as usize * 4;
            cropped.extend_from_slice(&buffer[start..start + region.width as usize * 4]);
        }
        cropped
    };
    let mut cropped = crop(rgba);
    let cropped_previous = previous.map(crop);

    let mut frame = indexed_frame(&cropped, cropped_previous.as_deref(), region)
        .unwrap_or_else(|| Frame::from_rgba_speed(region.width, region.height, &mut cropped, 10));
    frame.left = region.left;
    frame.top = region.top;
    frame.delay = delay.min(u16::MAX as u32) as u16;
    frame.dispose = DisposalMethod::Keep;
    frame
}

/// Index the pixels against an exact palette, mapping pixels unchanged from the
/// previous frame to a shared transparent index -- the previous frame shows
/// through, so runs of "no change" compress to almost nothing.  Lossless, and
/// faster than quantising.  Returns `None` for frames with more than 255
/// distinct colours (anti-aliased text in a full frame can exceed that); the
/// caller falls back to quantisation.
fn indexed_frame(rgba: &[u8], previous: Option<&[u8]>, region: &Region) -> Option<Frame<'static>> {
    const TRANSPARENT: u8 = 0;
    let mut lookup: HashMap<[u8; 3], u8> = HashMap::new();
    let mut palette = vec![0, 0, 0];
    let mut pixels = Vec::with_capacity(rgba.len() / 4);
    for (i, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
        if let Some(previous) = previous
            && previous[i * 4..i * 4 + 4] == *pixel
        {
            pixels.push(TRANSPARENT);
            continue;
        }
        let rgb = [pixel[0], pixel[1], pixel[2]];
        let index = match lookup.get(&rgb) {
            Some(&index) => index,
            None => {
                if lookup.len() == 255 {
                    return None;
                }
                let index = lookup.len() as u8 + 1;
                lookup.insert(rgb, index);
                palette.extend_from_slice(&rgb);
                index
            }
        };
        pixels.push(index);
    }
    Some(Frame {
        width: region.width,
        height: region.height,
        palette: Some(palette),
        transparent: previous.is_some().then_some(TRANSPARENT),
        buffer: pixels.into(),
        ..Frame::default()
    })
}

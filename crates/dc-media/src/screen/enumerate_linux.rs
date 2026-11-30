//! What the Go Live picker lists on Linux. No desktop lets an app list or picture other apps' windows (Wayland forbids
//! it; the ScreenCast portal does the choosing), so the desktop's own picker opens when the share starts: a window from
//! the Applications tab, a screen from the Screen tab. The Applications tab lists the applications playing sound, by
//! name and icon: picking one shares its sound only, as a shared window's process does on Windows, and the desktop
//! asks which of its windows to show. A last card shares a window with the sound of everything but gravecord.

use super::audio_linux::{self, Application};
use super::{Source, SourceId};
use crate::Picture;
use std::path::{Path, PathBuf};

/// The card on the Applications tab: the portal is asked for a window.
pub(crate) const PORTAL_WINDOW: u64 = 1;
/// The card on the Screen tab: the portal is asked for a screen.
pub(crate) const PORTAL_SCREEN: u64 = 1;

/// Used when no connected display reports a mode.
const FALLBACK_SIZE: (u32, u32) = (1920, 1080);

/// The cards. What is chosen is not known before the share starts, so both carry the largest connected display's size:
/// the encoder's picture is fitted to it, and a smaller window is letterboxed into it, never cut.
pub(crate) fn sources() -> Vec<Source> {
    let (width, height) = largest_display().unwrap_or(FALLBACK_SIZE);
    let mut sources: Vec<Source> = audio_linux::applications()
        .into_iter()
        .map(|application| Source {
            id: SourceId::Window(u64::from(application.pid)),
            icon: icon(&application),
            name: application.name,
            width,
            height,
            refresh_hz: 0,
        })
        .collect();
    sources.extend([
        Source {
            id: SourceId::Window(PORTAL_WINDOW),
            name: "Choose a window".to_owned(),
            width,
            height,
            refresh_hz: 0,
            icon: None,
        },
        Source {
            id: SourceId::Display(PORTAL_SCREEN),
            name: "Entire screen".to_owned(),
            width,
            height,
            refresh_hz: 0,
            icon: None,
        },
    ]);
    sources
}

/// The largest preferred mode among connected displays, from the kernel's DRM connectors (readable without asking the
/// compositor).
fn largest_display() -> Option<(u32, u32)> {
    std::fs::read_dir("/sys/class/drm")
        .ok()?
        .flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("status"))
                .is_ok_and(|status| status.trim() == "connected")
        })
        .filter_map(|entry| {
            let modes = std::fs::read_to_string(entry.path().join("modes")).ok()?;
            parse_mode(modes.lines().next()?)
        })
        .max_by_key(|(width, height)| u64::from(*width) * u64::from(*height))
}

/// `2560x1440` (some drivers add `i` for interlaced).
fn parse_mode(line: &str) -> Option<(u32, u32)> {
    let (width, height) = line.trim().split_once('x')?;
    let height = height.trim_end_matches(|c: char| !c.is_ascii_digit());
    let size = (width.parse().ok()?, height.parse().ok()?);
    (size.0 >= 2 && size.1 >= 2).then_some(size)
}

/// The process behind a window card, for its sound; the portal never says which app it shared.
/// The application card's process; the generic window card has none.
pub(crate) fn window_pid(handle: u64) -> Option<u32> {
    u32::try_from(handle).ok().filter(|&pid| pid > 1)
}

/// The largest icon a card shows.
const ICON_SIZE: u32 = 64;

/// The application's icon from the icon themes (hicolor and Flatpak's exports), by the name its stream gives or else
/// its own name, at most 64x64.
fn icon(application: &Application) -> Option<Picture> {
    let names = application
        .icon
        .iter()
        .cloned()
        .chain([application.name.to_lowercase().replace(' ', "-")]);
    names
        .flat_map(|name| icon_paths(&name))
        .find_map(|path| decode_png(&path))
}

fn icon_paths(name: &str) -> Vec<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        return Vec::new();
    }
    let mut roots = vec![
        PathBuf::from("/usr/share/icons/hicolor"),
        PathBuf::from("/var/lib/flatpak/exports/share/icons/hicolor"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        let home = Path::new(&home);
        roots.push(home.join(".local/share/icons/hicolor"));
        roots.push(home.join(".local/share/flatpak/exports/share/icons/hicolor"));
    }
    let mut paths = Vec::new();
    for size in ["64x64", "48x48", "128x128", "256x256", "32x32"] {
        for root in &roots {
            paths.push(root.join(size).join("apps").join(format!("{name}.png")));
        }
    }
    paths.push(PathBuf::from(format!("/usr/share/pixmaps/{name}.png")));
    paths
}

/// An 8-bit RGB or RGBA PNG of at most 512x512, scaled to fit [`ICON_SIZE`].
fn decode_png(path: &Path) -> Option<Picture> {
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width, reader.info().height);
    if width == 0 || height == 0 || width > 512 || height > 512 {
        return None;
    }
    let mut buffer = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buffer).ok()?;
    let rgba: Vec<u8> = match frame.color_type {
        png::ColorType::Rgba => buffer[..frame.buffer_size()].to_vec(),
        png::ColorType::Rgb => buffer[..frame.buffer_size()]
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => buffer[..frame.buffer_size()]
            .chunks_exact(2)
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => buffer[..frame.buffer_size()]
            .iter()
            .flat_map(|&g| [g, g, g, 255])
            .collect(),
        png::ColorType::Indexed => return None,
    };
    shrink_icon(&rgba, width, height)
}

/// A box filter down to fit [`ICON_SIZE`], averaging premultiplied colour so transparent edges stay clean.
fn shrink_icon(rgba: &[u8], width: u32, height: u32) -> Option<Picture> {
    let (out_w, out_h) =
        crate::fit_size(width, height, ICON_SIZE.min(width), ICON_SIZE.min(height));
    let (out_w, out_h) = (out_w.max(1), out_h.max(1));
    let mut data = Vec::with_capacity((out_w * out_h * 4) as usize);
    for oy in 0..out_h {
        let (y0, y1) = (
            oy * height / out_h,
            ((oy + 1) * height / out_h).max(oy * height / out_h + 1),
        );
        for ox in 0..out_w {
            let (x0, x1) = (
                ox * width / out_w,
                ((ox + 1) * width / out_w).max(ox * width / out_w + 1),
            );
            let mut sum = [0u64; 4];
            for y in y0..y1 {
                for x in x0..x1 {
                    let at = ((y * width + x) * 4) as usize;
                    let alpha = u64::from(rgba[at + 3]);
                    for channel in 0..3 {
                        sum[channel] += u64::from(rgba[at + channel]) * alpha;
                    }
                    sum[3] += alpha;
                }
            }
            let count = u64::from((y1 - y0) * (x1 - x0));
            let mean = |channel: u64| channel.checked_div(sum[3]);
            match (mean(sum[0]), mean(sum[1]), mean(sum[2])) {
                (Some(red), Some(green), Some(blue)) => {
                    data.extend_from_slice(&[
                        red as u8,
                        green as u8,
                        blue as u8,
                        (sum[3] / count) as u8,
                    ]);
                }
                _ => data.extend_from_slice(&[0, 0, 0, 0]),
            }
        }
    }
    Picture::rgba(out_w, out_h, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_read_as_the_kernel_writes_them() {
        assert_eq!(parse_mode("2560x1440"), Some((2560, 1440)));
        assert_eq!(parse_mode("1920x1080i\n"), Some((1920, 1080)));
        assert_eq!(parse_mode("garbage"), None);
        assert_eq!(parse_mode("0x0"), None);
    }

    #[test]
    fn icons_shrink_to_fit_and_keep_their_transparency() {
        // 128x128: left half opaque red, right half transparent.
        let mut rgba = Vec::new();
        for _ in 0..128 {
            for x in 0..128 {
                rgba.extend_from_slice(if x < 64 {
                    &[255, 0, 0, 255]
                } else {
                    &[0, 0, 0, 0]
                });
            }
        }
        let icon = shrink_icon(&rgba, 128, 128).unwrap();
        assert_eq!((icon.width, icon.height), (64, 64));
        assert_eq!(&icon.data[..4], &[255, 0, 0, 255]);
        assert_eq!(&icon.data[63 * 4..64 * 4], &[0, 0, 0, 0]);
    }
}

//! What a title that never chose gets: the game language from the UI's and the output
//! resolution from the display.

/// The console's system language code for a UI `locale`, English when the port has none for it.
#[must_use]
pub fn language(locale: &str) -> &'static str {
    match locale.split(['-', '_']).next() {
        Some("es") => "3",
        Some("fr") => "2",
        Some("de") => "4",
        Some("it") => "5",
        Some("ru") => "8",
        Some("ja") => "0",
        _ => "1",
    }
}

/// The largest `output_res` choice that fits a `width` by `height` display in pixels, either way
/// up; an integrated GPU stops at 1080p.
#[must_use]
pub fn output_resolution((width, height): (u16, u16), is_integrated: bool) -> &'static str {
    const SIZES: [(u16, u16, &str); 3] = [
        (3840, 2160, "3840x2160"),
        (2560, 1440, "2560x1440"),
        (1920, 1080, "1920x1080"),
    ];
    let (long, short) = (width.max(height), width.min(height));
    let limit = if is_integrated { 1080 } else { short };
    SIZES
        .into_iter()
        .find(|&(wide, high, _)| wide <= long && high <= short.min(limit))
        .map_or("1280x720", |(_, _, value)| value)
}

/// Whether the GPU the port picks is integrated, read from `psport-gpu-capabilities --gpus`:
/// tab-separated index, vendor, type, name, "1" on the port's own pick and PCI address.
/// `chosen` is the index the user forces. `None` when the answer names no such GPU.
pub(super) fn is_integrated(gpus: &str, chosen: Option<&str>) -> Option<bool> {
    gpus.lines().find_map(|line| {
        let mut fields = line.split('\t');
        let index = fields.next()?;
        let kind = fields.nth(1)?;
        let is_picked = fields.nth(1)? == "1";
        chosen
            .map_or(is_picked, |chosen| chosen == index)
            .then_some(kind == "integrated")
    })
}

/// The preferred mode in pixels of the display a game opens on, read from the kernel's DRM
/// connectors (`status` and `modes`,
/// [drm_sysfs.c](https://github.com/torvalds/linux/blob/v6.12/drivers/gpu/drm/drm_sysfs.c)):
/// the one external display connected, else the one built-in panel, since a compositor such as
/// gamescope moves to the external one when there is one. `None` when that isn't one display.
/// File I/O.
#[cfg(target_os = "linux")]
#[must_use]
pub fn display_size() -> Option<(u16, u16)> {
    let mut external = Vec::new();
    let mut internal = Vec::new();
    for entry in std::fs::read_dir("/sys/class/drm").ok()?.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some((_, connector)) = name.to_str().and_then(|name| name.split_once('-')) else {
            continue;
        };
        let path = entry.path();
        let is_connected =
            std::fs::read_to_string(path.join("status")).is_ok_and(|status| status.trim() == "connected");
        if !is_connected {
            continue;
        }
        let Some(size) = std::fs::read_to_string(path.join("modes"))
            .ok()
            .and_then(|modes| modes.lines().next().and_then(mode_size))
        else {
            continue;
        };
        if ["eDP", "LVDS", "DSI"].iter().any(|panel| connector.starts_with(panel)) {
            internal.push(size);
        } else {
            external.push(size);
        }
    }
    match (external.as_slice(), internal.as_slice()) {
        ([one], _) | ([], [one]) => Some(*one),
        _ => None,
    }
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub const fn display_size() -> Option<(u16, u16)> {
    None
}

/// `1280x800`, or `1920x1080i` for an interlaced mode.
#[cfg(target_os = "linux")]
fn mode_size(mode: &str) -> Option<(u16, u16)> {
    let (width, height) = mode.trim().split_once('x')?;
    let height = height.trim_end_matches(|ch: char| !ch.is_ascii_digit());
    Some((width.parse().ok()?, height.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::{is_integrated, language, output_resolution};

    #[test]
    fn the_game_language_follows_the_ui() {
        assert_eq!(language("es"), "3");
        assert_eq!(language("fr-FR"), "2");
        assert_eq!(language("ja"), "0");
        assert_eq!(language("pt"), "1");
    }

    #[test]
    fn the_output_fits_the_display_and_the_gpu() {
        assert_eq!(output_resolution((3840, 2160), false), "3840x2160");
        assert_eq!(output_resolution((3840, 2160), true), "1920x1080");
        assert_eq!(output_resolution((3440, 1440), false), "2560x1440");
        assert_eq!(output_resolution((1280, 800), false), "1280x720");
        assert_eq!(output_resolution((800, 1280), true), "1280x720");
        assert_eq!(output_resolution((2160, 3840), false), "3840x2160");
    }

    #[test]
    fn the_ports_own_gpu_decides_unless_one_is_forced() {
        let gpus = "0\t0x1002\tintegrated\tAPU\t0\t00:01\n1\t0x10de\tdiscrete\tRTX\t1\t00:02\n";
        assert_eq!(is_integrated(gpus, None), Some(false));
        assert_eq!(is_integrated(gpus, Some("0")), Some(true));
        assert_eq!(is_integrated(gpus, Some("7")), None);
        assert_eq!(is_integrated("", None), None);
    }
}

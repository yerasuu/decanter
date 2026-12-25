//! The executable images a report may name. A shape cannot tell `libvulkan_radeon.so` from a library
//! someone wrote and named after themselves, and the server has no identity list, so the names are listed.

/// File names without their extension, nor the version a `-` sets apart (`libavcodec-62`).
const KNOWN: &[&str] = &[
    // decanter and psport
    "decanter",
    "eboot",
    "libpsport-gpu",
    "libpsport-net",
    "libpsport_dlss",
    "psport",
    "psport_dlss",
    // What psport ships beside it
    "libSDL2",
    "libSDL3",
    "libavcodec",
    "libavfilter",
    "libavformat",
    "libavutil",
    "libcrypto",
    "libcurl",
    "libfmt",
    "libintl",
    "libnvidia-ngx-dlss",
    "libssl",
    "libswresample",
    "libswscale",
    "libz",
    "libzstd",
    // C and C++ runtimes
    "libc",
    "libdl",
    "libgcc_s",
    "libgcc_s_seh",
    "libm",
    "libpthread",
    "librt",
    "libunwind",
    "libwinpthread",
    "msvcp140",
    "ntdll",
    "ucrtbase",
    "vcruntime140",
    "vcruntime140_1",
    // Windows
    "advapi32",
    "combase",
    "comctl32",
    "d3d10",
    "d3d11",
    "d3d12",
    "d3d9",
    "gdi32",
    "gdi32full",
    "imm32",
    "kernel32",
    "kernelbase",
    "mmdevapi",
    "ole32",
    "opengl32",
    "rpcrt4",
    "setupapi",
    "shell32",
    "user32",
    "win32u",
    "winhttp",
    "ws2_32",
    "xinput1_3",
    "xinput1_4",
    "xinput9_1_0",
    // Graphics drivers
    "amdvlk64",
    "amdxc64",
    "atidxx64",
    "atio6axx",
    "igvk64",
    "libEGL",
    "libEGL_mesa",
    "libEGL_nvidia",
    "libGL",
    "libGLX",
    "libGLX_mesa",
    "libGLX_nvidia",
    "libGLdispatch",
    "libLLVM",
    "libMoltenVK",
    "libOpenGL",
    "libdrm",
    "libdrm_amdgpu",
    "libdrm_intel",
    "libdrm_nouveau",
    "libgallium",
    "libgbm",
    "libnvidia-eglcore",
    "libnvidia-glcore",
    "libnvidia-glvkspirv",
    "libnvidia-gpucomp",
    "libnvidia-tls",
    "libvulkan",
    "libvulkan_asahi",
    "libvulkan_dzn",
    "libvulkan_freedreno",
    "libvulkan_gfxstream",
    "libvulkan_intel",
    "libvulkan_intel_hasvk",
    "libvulkan_lvp",
    "libvulkan_nouveau",
    "libvulkan_panfrost",
    "libvulkan_radeon",
    "libvulkan_virtio",
    "nvapi64",
    "nvgpucomp64",
    "nvoglv64",
    "nvwgf2umx",
    "vulkan",
    // Vulkan layers and overlays, a common cause of a crash that is not psport's
    "graphics-hook64",
    "libMangoHud",
    "libMangoHud_dlsym",
    "libMangoHud_opengl",
    "libMangoHud_shim",
    "libVkLayer_FROG_gamescope_wsi",
    "libVkLayer_FROG_gamescope_wsi_x86_64",
    "libVkLayer_MESA_anti_lag",
    "libVkLayer_MESA_device_select",
    "libVkLayer_MESA_overlay",
    "libVkLayer_khronos_validation",
    "libVkLayer_steam_fossilize",
    "libVkLayer_obs_vkcapture",
    "libgamemode",
    "libgamemodeauto",
    "librenderdoc",
    "libvkbasalt",
    "rtsshooks64",
    // Sound, windows and input
    "libX11",
    "libasound",
    "libdecor",
    "libpipewire",
    "libpulse",
    "libpulsecommon",
    "libudev",
    "libwayland-client",
    "libxcb",
    // The PS4's own modules without Sony's prefix, and the sound engines its games ship
    "libfmod",
    "libfmodL",
    "libfmodex",
    "libfmodstudio",
    "libkernel",
    "libkernel_sys",
    "libkernel_web",
];

/// Whether `extension` is of the files Windows loads code from. It takes their names in any case, and its own
/// loader reports `KERNEL32.DLL` and `combase.dll` side by side.
pub fn is_windows_extension(extension: &str) -> bool {
    ["dll", "exe"].iter().any(|known| extension.eq_ignore_ascii_case(known))
}

/// Whether `name`, a file name already of an image's shape, is one of [`KNOWN`]; the case counts except in a
/// Windows file.
pub fn is_listed_image(name: &str) -> bool {
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    let unversioned = stem
        .rsplit_once('-')
        .filter(|(_, version)| (1..=3).contains(&version.len()) && version.bytes().all(|b| b.is_ascii_digit()))
        .map_or(stem, |(base, _)| base);
    if is_windows_extension(extension) {
        KNOWN
            .iter()
            .any(|known| known.eq_ignore_ascii_case(stem) || known.eq_ignore_ascii_case(unversioned))
    } else {
        KNOWN.contains(&stem) || KNOWN.contains(&unversioned)
    }
}

/// Whether `name`, a file name already of an image's shape, is a listed one or a module of the PS4's system:
/// `libSceFios2.prx`, Sony's prefix on a console's extension.
pub fn is_known_image(name: &str) -> bool {
    is_listed_image(name)
        || name.rsplit_once('.').is_some_and(|(stem, extension)| {
            matches!(extension, "prx" | "sprx")
                && stem
                    .strip_prefix("libSce")
                    .is_some_and(|module| module.starts_with(|c: char| c.is_ascii_uppercase()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clean::is_reportable_image;
    use crate::validate::rules::is_module;

    fn is_named(name: &str) -> bool {
        let (message, frame) = (is_reportable_image(name), is_module(name));
        assert_eq!(message, frame, "a message and a frame disagree on {name}");
        message
    }

    #[test]
    fn every_listed_name_passes_and_in_any_case_only_as_a_windows_file() {
        for stem in KNOWN {
            let (upper, lower) = (stem.to_ascii_uppercase(), stem.to_ascii_lowercase());
            for name in [
                format!("{stem}.dll"),
                format!("{upper}.DLL"),
                format!("{lower}.dll"),
                format!("{upper}.exe"),
                format!("{stem}.so"),
            ] {
                assert!(is_named(&name), "{name}");
            }
            for other in [upper, lower].iter().filter(|other| other != stem) {
                assert!(!KNOWN.contains(&other.as_str()), "{other} is listed twice");
                assert!(!is_named(&format!("{other}.so")), "{other}.so");
            }
        }
    }

    #[test]
    fn a_name_near_a_listed_one_is_refused() {
        for name in [
            "combase2.dll",
            "my_combase.dll",
            "combase-john.dll",
            "combase.john.dll",
            "combase_1.dll",
            "john.combase.dll",
            "ws2_32john.dll",
            "ws2_33.dll",
            "ws2-32.dll",
            "vcruntime140_2.dll",
            "xinput1_5.dll",
            "xinput9_1_0_1.dll",
            "KERNEL32JOHN.DLL",
            "KERNEL32-1234.DLL",
            "KERNEL32.DLL.john",
            "KERNEL32.",
            ".DLL",
            "JOHN.DLL",
            "JOHN32.DLL",
            "LIBJOHN.DLL",
            "LIBSCEFIOS2.DLL",
            "libSceFios2.PRX",
            "C:combase.dll",
            "comb\u{e0}se.dll",
            "\u{212a}ERNEL32.DLL",
        ] {
            assert!(!is_named(name), "{name}");
        }
    }
}

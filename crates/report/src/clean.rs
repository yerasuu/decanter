//! The public, clean version of a raw log (decision #1060).
//!
//! A raw log is never published. What is published is the list of its lines that are instances
//! of the report vocabulary's templates, each kept as its template id and typed slots, with counts
//! of the rest. A line stays only when a template matches it and every slot also passes the
//! stricter rule of [`is_public_slot`]; any other line, and the `{_}` text of a kept one, is
//! dropped and counted. The readable text is rebuilt from the template and the slots when it is
//! shown, never taken from the line, so the result holds no free text by construction.

use serde::{Deserialize, Serialize};

use crate::schema::{Message, Product, Slot};
use crate::sources::day_log::failing_line;
use crate::text::{cap_line, is_known_image, is_listed_image};
use crate::validate::{Rejection, Rule};
use crate::vocab::{self, Family, MAX_LINE, Matcher};

/// Written in every new log. Bumped when the stored form changes meaning or a rule gets stricter, so that a
/// log already stored is read back under the rule it was kept by ([`ImageRule::of_version`]).
pub const CLEAN_VERSION: u32 = 2;
/// Lines a clean log keeps at most; past it the rest of the log is not examined.
pub const MAX_CLEAN_LINES: usize = 2000;
/// Bytes of a raw log read at most, the server's own cap on an attachment.
pub const MAX_CLEAN_INPUT: usize = 5 * 1024 * 1024;
/// The stored form of the largest clean log is a few hundred kilobytes; anything above is refused
/// before it is parsed.
pub const MAX_CLEAN_BYTES: usize = 1024 * 1024;

/// Single-word function names that real failure lines carry; any other plain word in a call slot
/// could be a user or host name (#1033), so it is not published.
const CALL_WORDS: &[&str] = &[
    "Allocate",
    "Bind",
    "Close",
    "Create",
    "Destroy",
    "Dispatch",
    "Draw",
    "Flush",
    "Free",
    "Init",
    "Initialize",
    "Load",
    "Map",
    "Open",
    "Present",
    "Read",
    "Release",
    "Reset",
    "Signal",
    "Start",
    "Stop",
    "Submit",
    "Unload",
    "Unmap",
    "Wait",
    "Write",
    "main",
    "operator",
];

/// First words of the C library's snake-case names (`pthread_create`, `__cxa_atexit`); a name made
/// only of plain words joined by `_` with any other head (`john_smith`) could be someone's.
const SNAKE_HEADS: &[&str] = &[
    "aio",
    "clock",
    "cxa",
    "fcntl",
    "get",
    "gettimeofday",
    "is",
    "mem",
    "mmap",
    "mprotect",
    "munmap",
    "nanosleep",
    "posix",
    "pthread",
    "sce",
    "sched",
    "sem",
    "set",
    "sigaction",
    "std",
    "str",
    "sys",
];

/// Image stems that are one plain word and still name no one.
const IMAGE_WORDS: &[&str] = &[
    "KERNELBASE",
    "decanter",
    "eboot",
    "libc",
    "libdl",
    "libm",
    "libpthread",
    "ntdll",
    "psport",
    "ucrtbase",
];

/// Plain words that stand between a Vulkan valid-usage id's command and its number
/// (`VUID-vkCmdDraw-None-09600`).
const VUID_WORDS: &[&str] = &[
    "Builtin",
    "Capability",
    "Component",
    "Execution",
    "Input",
    "Interface",
    "Location",
    "None",
    "Output",
    "Shader",
    "Storage",
    "Uniform",
    "Variable",
    "Workgroup",
    "buffer",
    "count",
    "device",
    "extent",
    "flags",
    "format",
    "image",
    "layout",
    "memory",
    "module",
    "offset",
    "pipeline",
    "queue",
    "range",
    "sampler",
    "samples",
    "size",
    "stage",
    "stride",
    "type",
];

/// What of a log may be shown to anyone: the stored form, re-checked by [`validate_clean_log`]
/// whenever it is read back.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanLog {
    pub version: u32,
    pub product: Product,
    /// Lines of the log examined, blank ones included.
    pub total: u32,
    /// Examined lines at error level (psport's `ERROR:`, `STOP:`, faults and GPU `<Error>` or
    /// `<Critical>`; decanter's `ERROR`), kept or not.
    pub errors: u32,
    /// Examined lines not kept: `total` minus the kept ones.
    pub omitted: u32,
    /// The log was longer than [`MAX_CLEAN_INPUT`] or the line cap was reached: the rest of it was
    /// not examined and is in no count.
    pub capped: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<CleanLine>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanLine {
    /// 1-based, in the raw log.
    pub line: u32,
    pub message: Message,
}

/// What an image of a clean log is held to.
#[derive(Clone, Copy)]
enum ImageRule {
    /// The shape alone, which any `lib…` name passes: only for logs stored before the closed list, since
    /// refusing one of their lines would turn a published page into an error.
    Shape,
    /// The closed list a report's own images are held to.
    Listed,
}

impl ImageRule {
    const fn of_version(version: u32) -> Option<Self> {
        match version {
            1 => Some(Self::Shape),
            CLEAN_VERSION => Some(Self::Listed),
            _ => None,
        }
    }
}

const fn family(product: Product) -> Family {
    match product {
        Product::Decanter => Family::Decanter,
        Product::Psport => Family::Psport,
    }
}

/// `deck`, `Deck`, `DECK`: letters only, in one case or capitalized.
fn is_plain_word(text: &str) -> bool {
    let rest = text.get(1..).unwrap_or_default();
    !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_alphabetic())
        && (rest.bytes().all(|b| b.is_ascii_lowercase()) || text.bytes().all(|b| b.is_ascii_uppercase()))
}

/// Ids, serials, tokens and addresses carry runs of digits or many groups of them; code names
/// (`sceNpMatching2SetDefaultRequestOptParam`, `libSceFios2`) carry two groups at most.
fn has_id_digits(text: &str) -> bool {
    let bytes = text.as_bytes();
    let groups = bytes
        .iter()
        .enumerate()
        .filter(|&(at, b)| b.is_ascii_digit() && (at == 0 || bytes.get(at - 1).is_some_and(|p| !p.is_ascii_digit())))
        .count();
    groups > 2 || bytes.windows(4).any(|w| w.iter().all(u8::is_ascii_digit))
}

/// A part of an identifier that names code rather than someone: never a lone plain word unless
/// `words` lists it.
fn is_code_name(part: &str, words: &[&str]) -> bool {
    !part.is_empty() && !has_id_digits(part) && (!is_plain_word(part) || words.contains(&part))
}

/// `sceKernelOpen`, `Foo::Bar` with each part starting as an identifier does, so `fe80::1c2b` (an
/// address the call shape also reads) is refused.
fn is_public_call(name: &str) -> bool {
    name.split("::").all(|part| {
        let core = part.trim_start_matches(['_', '~']);
        let mut words = core.split('_').filter(|word| !word.is_empty());
        let snake_of_plain_words = core.contains('_') && words.clone().all(is_plain_word);
        core.starts_with(|c: char| c.is_ascii_alphabetic())
            && !core.contains(':')
            && is_code_name(core, CALL_WORDS)
            && (!snake_of_plain_words || words.next().is_some_and(|head| SNAKE_HEADS.contains(&head)))
    })
}

/// By shape alone, for what no list settles: a console's module or a log stored under [`ImageRule::Shape`]. A
/// system image, a `lib` one (`libpsport-gpu.dll`, `libSceFios2.prx`) or a lowercase name
/// with a version or width in it (`vulkan-1.dll`, `nvoglv64.dll`); an executable's name is often
/// the user's own, so a plain one is refused.
fn is_public_image(name: &str) -> bool {
    // No log stored under the shape rule holds an extension in capitals, so it does not gain them.
    let Some((stem, _)) = name
        .rsplit_once('.')
        .filter(|(_, extension)| extension.bytes().all(|b| b.is_ascii_lowercase()))
    else {
        return false;
    };
    let parts_fit = |text: &str| {
        !text.contains('.')
            && !has_id_digits(text)
            && text
                .split(['-', '_'])
                .all(|part| !part.is_empty() && !has_id_digits(part))
    };
    IMAGE_WORDS.contains(&stem)
        || stem
            .strip_prefix("lib")
            .is_some_and(|rest| !rest.is_empty() && parts_fit(rest))
        || (stem.len() <= 24
            && stem.bytes().any(|b| b.is_ascii_digit())
            && stem
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && parts_fit(stem))
}

/// `VUID-<command or structure>-<words>-<five digits>`, every word a code name.
fn is_public_vuid(name: &str) -> bool {
    let parts: Vec<&str> = name.split('-').collect();
    let (Some(&"VUID"), Some(api), Some(number)) = (parts.first(), parts.get(1), parts.last()) else {
        return false;
    };
    let middle = parts.get(2..parts.len().saturating_sub(1)).unwrap_or_default();
    ["vk", "Vk", "Runtime", "Standalone"]
        .iter()
        .any(|prefix| api.starts_with(prefix))
        && is_code_name(api, &[])
        && number.len() == 5
        && number.bytes().all(|b| b.is_ascii_digit())
        && !has_id_digits(&middle.concat())
        && middle
            .iter()
            .all(|part| part.starts_with(|c: char| c.is_ascii_alphabetic()) && is_code_name(part, VUID_WORDS))
}

/// Stricter than the vocabulary's own slot rules, for text anyone reads: a shape rule cannot tell
/// a one-word user, host or device name from a technical word, and the server has no identity list
/// to tell them apart, so a slot that could be one is refused. `VK_ERROR_DEVICE_LOST` passes,
/// `DELL` does not; `sceKernelOpen` passes, `yerasuu` does not.
fn is_public_slot(slot: &Slot, images: ImageRule) -> bool {
    match slot {
        Slot::Call(name) => is_public_call(name),
        Slot::Image(name) => match images {
            ImageRule::Shape => is_public_image(name),
            ImageRule::Listed => is_reportable_image(name),
        },
        Slot::Const(name) => name.contains('_') && name.split('_').all(|part| !part.is_empty() && !has_id_digits(part)),
        Slot::Vuid(name) => is_public_vuid(name),
        Slot::Number(_) | Slot::Offset(_) | Slot::Code(_) | Slot::Version(_) | Slot::Class(_) | Slot::Choice(_) => true,
    }
}

/// An image a report's message may name, which a fault's frames then may too: the extension of an
/// executable on a name from the closed list. A listed name needs no shape of its own, because the public one
/// refuses many that Windows has (`combase.dll`, `ws2_32.dll`); a console's module is known by its prefix alone, so
/// the rest of its name is still held to it.
pub fn is_reportable_image(name: &str) -> bool {
    vocab::is_image(name) && (is_listed_image(name) || (is_known_image(name) && is_public_image(name)))
}

/// What a report's message slots are held to beyond their shape. An image or a constant is read out of
/// text the port does not write (a module path, a driver's words), so it could be a third-party file
/// or a device; an image is also held to the closed list, as a fault's frames are, since both name the same
/// one. A call is the port's own function or an import, and holding it to the public rule
/// would drop mangled symbols and one-word functions, which tell one failure from another.
pub fn is_reportable_slot(slot: &Slot) -> bool {
    match slot {
        Slot::Image(_) | Slot::Const(_) => is_public_slot(slot, ImageRule::Listed),
        Slot::Call(_)
        | Slot::Vuid(_)
        | Slot::Number(_)
        | Slot::Offset(_)
        | Slot::Code(_)
        | Slot::Version(_)
        | Slot::Class(_)
        | Slot::Choice(_) => true,
    }
}

fn is_public(message: &Message, images: ImageRule) -> bool {
    let fits = |slots: &[Slot]| slots.iter().all(|slot| is_public_slot(slot, images));
    fits(&message.slots) && message.cause.as_ref().is_none_or(|cause| fits(&cause.slots))
}

fn is_psport_error(line: &str) -> bool {
    line.starts_with("ERROR:")
        || line.starts_with("STOP:")
        || line.contains("fault (signal")
        || line.contains("Fault (signal")
        || (line.starts_with("GPU [") && (line.contains("<Error>") || line.contains("<Critical>")))
}

/// The line's level and, when it can be one, its message as the vocabulary reads it.
fn read_line(line: &str, family: Family, matcher: &Matcher) -> (bool, Option<Message>) {
    let head = cap_line(line, MAX_LINE).trim();
    let whole = line.len() <= MAX_LINE;
    match family {
        Family::Psport => (is_psport_error(head), whole.then(|| matcher.normalize(head)).flatten()),
        Family::Decanter => (
            head.split_whitespace().nth(1) == Some("ERROR"),
            whole
                .then(|| failing_line(head))
                .flatten()
                .and_then(|message| matcher.normalize(&message)),
        ),
    }
}

/// The public, clean version of `text`, a raw log of `product`: the lines that are instances of
/// its vocabulary, at most `max_lines` (and never more than [`MAX_CLEAN_LINES`]), and counts of
/// the rest.
///
/// Linear in the input: only the first [`MAX_CLEAN_INPUT`] bytes are read, a line longer than
/// the vocabulary's longest is counted without being matched, and once the line cap is reached
/// nothing more is examined.
#[must_use]
pub fn clean_log(text: &str, product: Product, max_lines: usize) -> CleanLog {
    let max_lines = max_lines.min(MAX_CLEAN_LINES);
    let family = family(product);
    let matcher = Matcher::new(family);
    let input = cap_line(text, MAX_CLEAN_INPUT);
    let mut log = CleanLog {
        version: CLEAN_VERSION,
        product,
        total: 0,
        errors: 0,
        omitted: 0,
        capped: input.len() < text.len(),
        lines: Vec::new(),
    };
    for (index, line) in input.lines().enumerate() {
        if log.lines.len() >= max_lines {
            log.capped = true;
            break;
        }
        let Ok(number) = u32::try_from(index + 1) else {
            log.capped = true;
            break;
        };
        log.total = number;
        let (error, message) = read_line(line, family, &matcher);
        log.errors += u32::from(error);
        if let Some(message) = message.filter(|message| is_public(message, ImageRule::Listed)) {
            log.lines.push(CleanLine { line: number, message });
        }
    }
    log.omitted = log.total - u32::try_from(log.lines.len()).unwrap_or(log.total);
    log
}

/// Parses and checks a stored clean log of `product` before it is shown.
///
/// # Errors
///
/// Every rejection found: the shape is checked first and stops at its first miss; then the counts,
/// the line numbers, each message against the vocabulary and each slot against the public rule of
/// the log's own version.
pub fn validate_clean_log(bytes: &[u8], product: Product) -> Result<CleanLog, Vec<Rejection>> {
    if bytes.len() > MAX_CLEAN_BYTES {
        return Err(vec![Rejection::new("", Rule::TooLarge)]);
    }
    let log: CleanLog = serde_json::from_slice(bytes).map_err(|_| vec![Rejection::new("", Rule::Syntax)])?;
    let mut out = Vec::new();
    let images = ImageRule::of_version(log.version).unwrap_or_else(|| {
        out.push(Rejection::new("version", Rule::Schema));
        ImageRule::Listed
    });
    if log.product != product {
        out.push(Rejection::new("product", Rule::Product));
    }
    if log.lines.len() > MAX_CLEAN_LINES {
        out.push(Rejection::new("lines", Rule::TooMany));
    }
    if log.errors > log.total {
        out.push(Rejection::new("errors", Rule::OutOfRange));
    }
    let kept = u32::try_from(log.lines.len()).unwrap_or(u32::MAX);
    if log.total.checked_sub(kept) != Some(log.omitted) {
        out.push(Rejection::new("omitted", Rule::OutOfRange));
    }
    let family = family(product);
    let mut previous = 0;
    for (index, line) in log.lines.iter().enumerate() {
        if line.line <= previous || line.line > log.total {
            out.push(Rejection::new(format!("lines[{index}].line"), Rule::OutOfRange));
        }
        previous = line.line;
        let path = format!("lines[{index}].message");
        vocab::check_at(&path, &line.message, family, &mut out);
        if !is_public(&line.message, images) {
            out.push(Rejection::new(path, Rule::BadSlot));
        }
    }
    if out.is_empty() { Ok(log) } else { Err(out) }
}

/// The readable text of a message of `product`'s vocabulary, rebuilt from its template and slots;
/// `None` when the template is unknown or a slot does not fit it.
#[must_use]
pub fn message_text(message: &Message, product: Product) -> Option<String> {
    vocab::render(message, family(product))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate::validate;
    use crate::vocab::normalize;

    fn named(line: &str) -> Option<(String, Vec<Slot>)> {
        normalize(line, Family::Psport).map(|message| (message.template, message.slots))
    }

    fn report(template: &str, slots: &str) -> String {
        format!(
            r#"{{"schema":2,"product":"psport","date":"2026-12-25","decanter":{{}},"psport":{{}},"system":{{"os":"linux"}},"game":{{"title_id":"CUSA03173"}},"failure":{{"kind":"crash","count":1,"message":{{"template":"{template}","slots":[{slots}]}}}}}}"#
        )
    }

    fn image_report(image: &str) -> String {
        report(
            "psport.fault.host_image",
            &format!(
                r#"{{"type":"number","value":11}},{{"type":"image","value":"{image}"}},{{"type":"offset","value":16}}"#
            ),
        )
    }

    #[test]
    fn a_report_never_names_a_third_party_module() {
        for module in [
            "JohnsTrainer.dll",
            "my-overlay.so",
            "Game.exe",
            "LibraryOfJohn.dll",
            "libjohn.so",
            "libJohnsTrainer-2.dll",
            "john2.dll",
            "libSceJohn.dll",
        ] {
            let line = format!("Host fault (signal 11) in /home/x/{module}+0x10 (Hook), address 0x0");
            assert_eq!(named(&line), None, "{module}");
            let rejected = validate(image_report(module).as_bytes()).err().unwrap_or_default();
            assert!(
                rejected
                    .iter()
                    .any(|r| r.path == "failure.message.slots[1]" && r.rule == Rule::BadSlot),
                "{module}: {rejected:?}"
            );
        }
    }

    #[test]
    fn a_report_still_names_the_ports_and_the_systems_modules() {
        for module in LISTED.iter().chain(LISTED_OF_ANY_SHAPE) {
            let line =
                format!("Host fault (signal 11) in C:\\x\\{module}+0x10 (_ZN6Vulkan10Rasterizer4DrawEbj), address 0x0");
            assert_eq!(
                named(&line),
                Some((
                    "psport.fault.host".to_owned(),
                    vec![
                        Slot::Number(11),
                        Slot::Image((*module).to_owned()),
                        Slot::Offset(16),
                        Slot::Call("_ZN6Vulkan10Rasterizer4DrawEbj".to_owned()),
                    ]
                ))
            );
            assert!(validate(image_report(module).as_bytes()).is_ok(), "{module}");
        }
    }

    #[test]
    fn a_device_name_read_as_a_constant_leaves_the_rest_of_the_line() {
        let line = |body: &str| format!("GPU [Render] <Error> window.cpp:12 Present: {body}");
        assert_eq!(
            named(&line("DELL rejected the mode")).map(|(template, _)| template),
            Some("psport.gpu.other".to_owned())
        );
        assert_eq!(
            named(&line("VK_ERROR_DEVICE_LOST after submit")).map(|(template, _)| template),
            Some("psport.gpu.const".to_owned())
        );
    }

    fn stored_log(version: u32, image: &str) -> String {
        format!(
            r#"{{"version":{version},"product":"psport","total":1,"errors":1,"omitted":0,"capped":false,"lines":[{{"line":1,"message":{{"template":"psport.fault.host_image","slots":[{{"type":"number","value":11}},{{"type":"image","value":"{image}"}},{{"type":"offset","value":16}}]}}}}]}}"#
        )
    }

    fn is_shown(stored: &str) -> bool {
        validate_clean_log(stored.as_bytes(), Product::Psport).is_ok()
    }

    const UNLISTED: &[&str] = &["libjohn.so", "libJohnsTrainer-2.dll", "john2.dll", "libSceJohn.dll"];
    const LISTED: &[&str] = &[
        "libpsport-gpu.dll",
        "libvulkan_radeon.so",
        "vulkan-1.dll",
        "ntdll.dll",
        "eboot.bin",
        "libSceFios2.prx",
    ];
    /// Listed too, but of a shape the older rule refuses.
    const LISTED_OF_ANY_SHAPE: &[&str] = &[
        "combase.dll",
        "mmdevapi.dll",
        "kernelbase.dll",
        "KERNEL32.DLL",
        "ws2_32.dll",
        "vcruntime140_1.dll",
        "xinput9_1_0.dll",
    ];

    #[test]
    fn a_new_clean_log_keeps_only_listed_images() -> Result<(), serde_json::Error> {
        for (images, kept) in [(UNLISTED, 0), (LISTED, 1), (LISTED_OF_ANY_SHAPE, 1)] {
            for image in images {
                let line = format!("Host fault (signal 11) in /home/x/{image}+0x10, address 0x0\n");
                let log = clean_log(&line, Product::Psport, MAX_CLEAN_LINES);
                assert_eq!(log.lines.len(), kept, "{image}");
                assert!(is_shown(&serde_json::to_string(&log)?), "{image}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_log_stored_under_the_old_rule_is_still_shown() {
        for image in UNLISTED.iter().chain(LISTED) {
            assert!(is_shown(&stored_log(1, image)), "{image}");
        }
        for image in ["JohnsTrainer.dll", "libjohn.DLL", "john2.DLL"] {
            assert!(!is_shown(&stored_log(1, image)), "{image}");
        }
    }

    #[test]
    fn a_log_stored_under_the_new_rule_is_held_to_it() {
        for image in UNLISTED {
            assert!(!is_shown(&stored_log(CLEAN_VERSION, image)), "{image}");
        }
        for image in LISTED.iter().chain(LISTED_OF_ANY_SHAPE) {
            assert!(is_shown(&stored_log(CLEAN_VERSION, image)), "{image}");
        }
    }

    #[test]
    fn a_log_of_an_unknown_version_is_refused() {
        for version in [0, CLEAN_VERSION + 1, u32::MAX] {
            assert!(!is_shown(&stored_log(version, "ntdll.dll")), "{version}");
        }
    }
}

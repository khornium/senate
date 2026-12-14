//! What kind of Mac this machine is (`macstudio`, `macbook`, …), so the
//! app can draw it as it is rather than guess from its role.
//!
//! Read once per process: on macOS from the device tree's `product-name`
//! (`Mac Studio (M5 Ultra)`), else from `hw.model` (`Macmini9,1`, as Intel
//! Macs name themselves). Anywhere else, or when neither says, `None`.

use std::sync::OnceLock;

/// This machine's hardware kind, detected once.
pub fn this_machine() -> Option<String> {
    static KIND: OnceLock<Option<String>> = OnceLock::new();
    KIND.get_or_init(detect).clone()
}

#[cfg(target_os = "macos")]
fn detect() -> Option<String> {
    let output = |program: &str, args: &[&str]| {
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    output("/usr/sbin/ioreg", &["-r", "-k", "product-name", "-d", "1"])
        .as_deref()
        .and_then(product_name)
        .and_then(|product| kind(&product))
        .or_else(|| {
            output("/usr/sbin/sysctl", &["-n", "hw.model"])
                .as_deref()
                .and_then(|model| kind(model.trim()))
        })
        .map(str::to_owned)
}

#[cfg(not(target_os = "macos"))]
fn detect() -> Option<String> {
    None
}

/// The `product-name` in `ioreg` text: `"product-name" = <"Mac Studio (M5 Ultra)">`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn product_name(ioreg: &str) -> Option<String> {
    ioreg.lines().find_map(|line| {
        let (_, value) = line.split_once("\"product-name\" = <\"")?;
        let (name, _) = value.split_once("\">")?;
        Some(name.to_owned())
    })
}

/// The kind a product name (`Mac Studio (M5 Ultra)`) or model identifier
/// (`MacBookPro16,1`) names. Apple silicon's `Mac14,6` names none.
pub fn kind(name: &str) -> Option<&'static str> {
    let compact: String = name.chars().filter(|c| !c.is_whitespace()).collect();
    let compact = compact.to_ascii_lowercase();
    [
        ("macstudio", "macstudio"),
        ("macmini", "macmini"),
        ("macpro", "macpro"),
        ("imac", "imac"),
        ("macbook", "macbook"),
    ]
    .into_iter()
    .find(|(prefix, _)| compact.starts_with(prefix))
    .map(|(_, kind)| kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_kinds_from_product_names_and_models() {
        for (name, want) in [
            ("Mac Studio (M5 Ultra)", Some("macstudio")),
            ("Mac Studio (2023)", Some("macstudio")),
            ("Mac mini (M4, 2024)", Some("macmini")),
            ("Mac Pro (2023)", Some("macpro")),
            ("iMac (24-inch, 2024)", Some("imac")),
            ("MacBook Pro (16-inch, 2023)", Some("macbook")),
            ("MacBook Air (13-inch, M3, 2024)", Some("macbook")),
            ("MacBookPro16,1", Some("macbook")),
            ("Macmini8,1", Some("macmini")),
            ("MacPro7,1", Some("macpro")),
            ("iMac20,1", Some("imac")),
            ("Mac14,6", None),
            ("", None),
        ] {
            assert_eq!(kind(name), want, "{name}");
        }
    }

    #[test]
    fn hardware_product_name_is_read_from_ioreg_text() {
        let text = "+-o product  <class IOPlatformDevice, id 0x1000002df>\n    {\n      \"product-name\" = <\"Mac Studio (M5 Ultra)\">\n      \"compatible\" = <\"J575dAP\">\n    }\n";
        assert_eq!(product_name(text).as_deref(), Some("Mac Studio (M5 Ultra)"));
        assert_eq!(product_name("nothing here"), None);
    }

    #[test]
    fn hardware_of_this_machine_is_stable() {
        assert_eq!(this_machine(), this_machine());
    }
}

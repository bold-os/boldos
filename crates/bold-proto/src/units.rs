//! Sizes in words, for people. One copy, so the helper's reasons and the CLI's views never say one size two ways.

/// "12.3 GB", "456 MB", "78 KB" from KiB: decimal units, as Finder shows them.
pub fn about_kb(kb: f64) -> String {
    let bytes = kb * 1024.0;
    if bytes >= 1e9 {
        format!("{:.1} GB", bytes / 1e9)
    } else if bytes >= 1e6 {
        format!("{:.0} MB", bytes / 1e6)
    } else {
        format!("{:.0} KB", bytes / 1e3)
    }
}

//! Terminal-safe text for CLI printers.
//!
//! Process names, command lines, working directories, and project names are
//! chosen by the process itself. Printing them raw lets a local process embed
//! C0, DEL, or C1 controls (for example ESC `[2J`) that rewrite the lines above
//! a kill prompt. `--json` must not use this helper: serde escapes the original
//! characters.

/// Visible stand-in for one control character in CLI text.
pub const CLI_CONTROL_PLACEHOLDER: char = '?';

/// Replace C0 controls (`U+0000..=U+001F`), DEL (`U+007F`), and C1 controls
/// (`U+0080..=U+009F`) with [`CLI_CONTROL_PLACEHOLDER`].
///
/// Other characters, including non-breaking space and the JSON encoder's
/// input, are unchanged.
pub fn sanitize_cli(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() {
                CLI_CONTROL_PLACEHOLDER
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_esc_clear_screen_with_a_visible_placeholder() {
        assert_eq!(sanitize_cli("\u{1b}[2J"), "?[2J");
        assert!(!sanitize_cli("\u{1b}[2J").contains('\u{1b}'));
    }

    #[test]
    fn replaces_c0_del_and_c1_only() {
        assert_eq!(sanitize_cli("\u{0}"), "?");
        assert_eq!(sanitize_cli("\u{1f}"), "?");
        assert_eq!(sanitize_cli(" "), " ");
        assert_eq!(sanitize_cli("~"), "~");
        assert_eq!(sanitize_cli("\u{7f}"), "?");
        assert_eq!(sanitize_cli("\u{80}"), "?");
        assert_eq!(sanitize_cli("\u{9b}[2J"), "?[2J");
        assert_eq!(sanitize_cli("\u{9f}"), "?");
        assert_eq!(sanitize_cli("\u{a0}"), "\u{a0}");
        assert_eq!(sanitize_cli("a\n\r\tb"), "a???b");
        assert_eq!(sanitize_cli("café 日本語 …"), "café 日本語 …");
        assert_eq!(sanitize_cli(""), "");
    }
}

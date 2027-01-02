//! Colors and bars for the terminal. Without a terminal the text is the same, without colors.

use std::collections::HashMap;

const BAR_CELLS: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tone {
    Good,
    Warn,
    Bad,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Paint {
    pub color: bool,
}

impl Paint {
    /// Colors only on a terminal, and never when `NO_COLOR` is set (no-color.org).
    pub fn for_output(is_terminal: bool, env: &HashMap<String, String>) -> Self {
        let set = |name: &str| env.get(name).is_some_and(|value| !value.is_empty());
        let dumb = env.get("TERM").is_some_and(|term| term == "dumb");
        Paint {
            color: is_terminal && !set("NO_COLOR") && !dumb,
        }
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.color && !text.is_empty() {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    pub fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    /// A command to copy.
    pub fn command(&self, text: &str) -> String {
        self.wrap("36", text)
    }

    pub fn tone(&self, tone: Tone, text: &str) -> String {
        let code = match tone {
            Tone::Good => "32",
            Tone::Warn => "33",
            Tone::Bad => "31",
        };
        self.wrap(code, text)
    }

    /// `label` in a column of `width`, before a value.
    pub fn label(&self, label: &str, width: usize) -> String {
        format!("  {}", self.dim(&format!("{label:<width$}")))
    }

    /// A share of a whole. Anything above zero shows at least one cell, and only 100% fills it.
    pub fn bar(&self, ratio: f64, tone: Tone) -> String {
        let cells = BAR_CELLS as f64;
        let filled = if ratio >= 1.0 {
            BAR_CELLS
        } else if ratio > 0.0 {
            (ratio * cells).round().clamp(1.0, cells - 1.0) as usize
        } else {
            0
        };
        self.tone(tone, &"█".repeat(filled)) + &self.dim(&"░".repeat(BAR_CELLS - filled))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_need_a_terminal_and_respect_no_color() {
        let paint = |is_terminal, env: &[(&str, &str)]| {
            let env = env.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            Paint::for_output(is_terminal, &env.collect()).color
        };
        assert!(paint(true, &[("TERM", "xterm-256color")]));
        assert!(paint(true, &[("NO_COLOR", "")]));
        assert!(!paint(false, &[]));
        assert!(!paint(true, &[("NO_COLOR", "1")]));
        assert!(!paint(true, &[("TERM", "dumb")]));
    }

    #[test]
    fn bars_are_honest_at_both_ends() {
        let filled = |ratio: f64| {
            let bar = Paint::default().bar(ratio, Tone::Good);
            assert_eq!(bar.chars().count(), BAR_CELLS);
            bar.matches('█').count()
        };
        let ratios = [0.0, 0.001, 0.5, 0.999, 1.0, 21.9, f64::INFINITY, f64::NAN];
        assert_eq!(ratios.map(filled), [0, 1, 10, 19, 20, 20, 20, 0]);
    }
}

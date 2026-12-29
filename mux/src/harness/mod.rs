//! Each harness's own code: how Wakterm finds its session, reads it, and
//! reads and answers its screen. The facts every harness has, such as its
//! programs and launch command, are in `crate::agent::HarnessSpec`.

pub mod agy;
pub mod claude;
pub mod devin;
pub mod gemini;
pub mod grok;
pub mod muse;
pub mod opencode;
pub mod pi;
pub mod qwen;
pub(crate) mod turns;

#[cfg(test)]
pub(crate) mod testing {
    /// The screen a terminal 100 columns wide shows after `output`.
    pub(crate) fn screen_after(output: &str) -> Vec<wakterm_term::Line> {
        #[derive(Debug)]
        struct Config;
        impl wakterm_term::TerminalConfiguration for Config {
            fn color_palette(&self) -> wakterm_term::color::ColorPalette {
                Default::default()
            }
        }
        let mut terminal = wakterm_term::Terminal::new(
            wakterm_term::TerminalSize {
                rows: 24,
                cols: 100,
                ..Default::default()
            },
            std::sync::Arc::new(Config),
            "test",
            "1",
            Box::new(Vec::new()),
        );
        terminal.advance_bytes(output.replace('\n', "\r\n"));
        let mut lines = Vec::new();
        terminal
            .screen()
            .for_each_phys_line(|_, line| lines.push(line.clone()));
        lines
    }
}

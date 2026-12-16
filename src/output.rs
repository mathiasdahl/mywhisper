use crate::console::Console;
use anyhow::{Context, Result};
use arboard::Clipboard;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use std::time::Duration;

use crate::term::{RawModeGuard, exit_on_ctrl_c};

#[derive(Debug, Clone, Copy, Default)]
pub struct OutputChannels {
    pub stdout: bool,
    pub clipboard: bool,
}

impl OutputChannels {
    pub fn from_cli(stdout_flag: bool, clipboard_flag: bool) -> Self {
        if stdout_flag || clipboard_flag {
            Self {
                stdout: stdout_flag,
                clipboard: clipboard_flag,
            }
        } else {
            Self {
                stdout: true,
                clipboard: false,
            }
        }
    }

    pub fn deliver(&self, text: &str, usage_line: Option<&str>, console: Console) -> Result<()> {
        if self.stdout {
            println!("{text}");
            if let Some(line) = usage_line {
                println!("{line}");
            }
        }
        if self.clipboard {
            copy_to_clipboard(text)?;
            if !self.stdout {
                console.copied_clipboard();
                if let Some(line) = usage_line {
                    console.transcript_usage(line);
                }
            }
        }
        Ok(())
    }
}

pub enum InteractiveOutput {
    Channels(OutputChannels),
    None,
}

pub fn prompt_output_channel(
    text: &str,
    usage_line: Option<&str>,
    console: Console,
) -> Result<InteractiveOutput> {
    console.blank_line();
    console.transcript_frame_top();
    console.transcript_body(text);
    if let Some(line) = usage_line {
        console.transcript_usage(line);
    }
    console.transcript_frame_bottom();
    console.output_menu();

    let _raw = RawModeGuard::new()?;
    read_output_channel_choice()
}

fn read_output_channel_choice() -> Result<InteractiveOutput> {
    loop {
        if event::poll(Duration::from_millis(100)).context("failed to poll keyboard")? {
            if let Event::Key(key) = event::read().context("failed to read keyboard event")? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                exit_on_ctrl_c(&key);
                return Ok(match key.code {
                    KeyCode::Char('s') | KeyCode::Char('S') => {
                        InteractiveOutput::Channels(OutputChannels {
                            stdout: true,
                            clipboard: false,
                        })
                    }
                    KeyCode::Char('c') | KeyCode::Char('C') => {
                        InteractiveOutput::Channels(OutputChannels {
                            stdout: false,
                            clipboard: true,
                        })
                    }
                    KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                        InteractiveOutput::None
                    }
                    _ => continue,
                });
            }
        }
    }
}

fn copy_to_clipboard(text: &str) -> Result<()> {
    Clipboard::new()
        .context("failed to open clipboard")?
        .set_text(text)
        .context("failed to write to clipboard")?;
    Ok(())
}

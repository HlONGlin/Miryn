use std::{
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{ensure, Context, Result};

use super::{NativeDisplay, VirtualDisplayBackend};

pub(super) struct XorgDummyDisplay {
    display: String,
    authority: Option<PathBuf>,
    saved: Option<Output>,
    modes: Vec<String>,
}

struct Output {
    display: NativeDisplay,
    primary: bool,
    mode: Option<(String, String)>,
}

impl XorgDummyDisplay {
    pub(super) fn new(display: &str, authority: Option<&Path>) -> Self {
        Self {
            display: display.into(),
            authority: authority.map(Path::to_owned),
            saved: None,
            modes: Vec::new(),
        }
    }

    fn run(&self, program: &str, args: &[&str]) -> Result<String> {
        let mut command = Command::new(program);
        command.env("DISPLAY", &self.display);
        if let Some(authority) = &self.authority {
            command.env("XAUTHORITY", authority);
        }
        let result = command
            .args(args)
            .output()
            .with_context(|| format!("run {program}"))?;
        ensure!(
            result.status.success(),
            "{program} failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(String::from_utf8(result.stdout)?)
    }

    fn configure(&mut self, width: u32, height: u32, hz: u32, extend: bool) -> Result<()> {
        if extend
            && self
                .saved
                .as_ref()
                .is_some_and(|saved| saved.mode.is_some())
        {
            self.remove()?;
        }
        if self.saved.is_none() {
            let query = self.run("xrandr", &["--query"])?;
            let mut outputs = Vec::<Output>::new();
            let mut right_edge = 0;
            let mut dummy = false;
            for line in query.lines() {
                let mut fields = line.split_whitespace();
                let Some(name) = fields.next() else { continue };
                if !line.starts_with(char::is_whitespace) {
                    let connection = fields.next();
                    let primary = fields.clone().next() == Some("primary");
                    let geometry = fields.find_map(parse_geometry);
                    if let Some((width, x, _)) = geometry {
                        right_edge = right_edge.max(x + width);
                    }
                    dummy = matches!(connection, Some("connected" | "disconnected"))
                        && name.strip_prefix("DUMMY").is_some_and(|id| {
                            !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
                        });
                    if dummy {
                        let (_, x, y) = geometry.unwrap_or_default();
                        outputs.push(Output {
                            display: NativeDisplay {
                                output: name.into(),
                                x,
                                y,
                            },
                            primary,
                            mode: None,
                        });
                    }
                } else if dummy {
                    if let Some(rate) = fields.find(|rate| rate.contains('*')) {
                        if let Some(output) = outputs.last_mut() {
                            output.mode =
                                Some((name.into(), rate.trim_end_matches(['*', '+']).into()));
                        }
                    }
                }
            }
            let mut output = outputs
                .into_iter()
                .filter(|output| !extend || !output.primary && output.mode.is_none())
                .min_by_key(|output| (!output.primary, output.mode.is_none()))
                .context("no suitable connected Xorg Dummy output")?;
            if output.mode.is_none() {
                output.display.x = right_edge;
            }
            self.saved = Some(output);
        }
        let display = self
            .saved
            .as_ref()
            .context("missing Xorg Dummy output")?
            .display
            .clone();
        let name = &display.output;
        let size = format!("{width}x{height}");
        let rate = hz.to_string();
        let position = format!("{}x{}", display.x, display.y);
        if self
            .run(
                "xrandr",
                &[
                    "--output", name, "--mode", &size, "--rate", &rate, "--pos", &position,
                ],
            )
            .is_ok()
        {
            return Ok(());
        }
        let modeline = self.run("cvt", &[&width.to_string(), &height.to_string(), &rate])?;
        let line = modeline
            .lines()
            .find_map(|line| line.strip_prefix("Modeline "))
            .context("cvt returned no modeline")?;
        let (_, timings) = line
            .trim_start()
            .strip_prefix('"')
            .and_then(|line| line.split_once('"'))
            .context("invalid cvt modeline")?;
        ensure!(
            timings
                .split_whitespace()
                .nth(1)
                .and_then(|width| width.parse().ok())
                == Some(width),
            "cvt could not represent the requested width"
        );
        let mode = format!("Miryn-{size}-{rate}");
        if !self.modes.contains(&mode) {
            let mut args = vec!["--newmode", &mode];
            args.extend(timings.split_whitespace());
            self.run("xrandr", &args)?;
            self.modes.push(mode.clone());
            self.run("xrandr", &["--addmode", name, &mode])?;
        }
        self.run(
            "xrandr",
            &["--output", name, "--mode", &mode, "--pos", &position],
        )?;
        Ok(())
    }
}

fn parse_geometry(value: &str) -> Option<(i32, i32, i32)> {
    let first = value.find(['+', '-'])?;
    let (size, offsets) = value.split_at(first);
    let second = offsets[1..].find(['+', '-'])? + 1;
    let (x, y) = offsets.split_at(second);
    Some((
        size.split_once('x')?.0.parse().ok()?,
        x.parse().ok()?,
        y.parse().ok()?,
    ))
}

impl VirtualDisplayBackend for XorgDummyDisplay {
    fn create_or_resize(&mut self, width: u32, height: u32, refresh_hz: u32) -> Result<()> {
        self.configure(width, height, refresh_hz, false)
    }

    fn extend(&mut self, width: u32, height: u32, refresh_hz: u32) -> Result<()> {
        self.configure(width, height, refresh_hz, true)
    }

    fn display(&self) -> Option<NativeDisplay> {
        self.saved.as_ref().map(|output| output.display.clone())
    }

    fn remove(&mut self) -> Result<()> {
        if let Some(output) = &self.saved {
            let NativeDisplay { output: name, x, y } = &output.display;
            if let Some((mode, rate)) = &output.mode {
                self.run(
                    "xrandr",
                    &[
                        "--output",
                        name,
                        "--mode",
                        mode,
                        "--rate",
                        rate,
                        "--pos",
                        &format!("{x}x{y}"),
                    ],
                )?;
            } else {
                self.run("xrandr", &["--output", name, "--off"])?;
            }
            for mode in &self.modes {
                let _ = self.run("xrandr", &["--delmode", name, mode]);
                let _ = self.run("xrandr", &["--rmmode", mode]);
            }
            self.modes.clear();
            self.saved = None;
        }
        Ok(())
    }
}

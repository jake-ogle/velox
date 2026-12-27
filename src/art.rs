//! Sleek modern `velox` geometric monogram avatar & visual branding.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mood {
    Idle,
    Thinking,
    Tool,
    Happy,
    Error,
}

impl Mood {
    pub fn label(self) -> &'static str {
        match self {
            Mood::Idle => "ready",
            Mood::Thinking => "thinking",
            Mood::Tool => "working",
            Mood::Happy => "done",
            Mood::Error => "oops",
        }
    }
}

/// Sleek obsidian / titanium / ice-cyan palette for `velox`.
pub const TERRACOTTA: (u8, u8, u8) = (92, 225, 230); // primary accent: ice-cyan #5CE1E6
pub const AMBER: (u8, u8, u8) = (240, 178, 102);     // thinking accent
pub const CREAM: (u8, u8, u8) = (242, 245, 250);     // crisp platinum white #F2F5FA
pub const MUTED: (u8, u8, u8) = (138, 146, 162);     // cool slate muted #8A92A2
pub const DIM: (u8, u8, u8) = (86, 94, 110);         // graphite dim #565E6E
pub const SAGE: (u8, u8, u8) = (102, 212, 152);      // emerald success
pub const CORAL: (u8, u8, u8) = (238, 102, 108);     // sharp coral error
pub const SKY: (u8, u8, u8) = (79, 142, 255);        // electric cobalt #4F8EFF
pub const SELECT_BG: (u8, u8, u8) = (22, 36, 48);    // deep obsidian-cyan dropdown highlight
pub const CODE_BG: (u8, u8, u8) = (26, 33, 44);      // subtle slate pill for inline code
pub const SLATE: (u8, u8, u8) = (112, 128, 152);     // cool titanium-slate border/accent

/// Sleek kinetic gradient stops (ice-cyan -> cobalt -> indigo-violet).
pub const MAC_RAINBOW: [(u8, u8, u8); 6] = [
    (92, 225, 230),  // ice-cyan
    (84, 194, 245),  // frost sky
    (79, 142, 255),  // cobalt
    (98, 114, 255),  // electric indigo
    (124, 96, 255),  // ultraviolet
    (152, 108, 255), // soft iris
];

fn pixel_rgb(ch: u8, mood: Mood) -> Option<(u8, u8, u8)> {
    let (core, glow) = match mood {
        Mood::Idle => ((92, 225, 230), (54, 128, 220)),
        Mood::Thinking => (AMBER, (166, 112, 54)),
        Mood::Tool => ((138, 242, 255), SKY),
        Mood::Happy => (SAGE, (54, 138, 96)),
        Mood::Error => (CORAL, (152, 56, 62)),
    };
    match ch {
        b'.' => None,
        b'W' => Some((246, 249, 255)), // specular edge white
        b'L' => Some((186, 198, 218)), // brushed platinum highlight
        b'M' => Some((118, 130, 152)), // titanium midtone
        b'D' => Some((68, 76, 94)),    // deep slate bevel
        b'C' => Some(core),            // kinetic core spark
        b'c' => Some(glow),            // outer core halo
        b'X' => Some((255, 255, 255)), // pure white core glint
        _ => None,
    }
}

/// 16x14 sleek geometric beveled **V** monogram (rendered as 7 half-block lines).
fn avatar_grid(mood: Mood) -> [&'static [u8; 16]; 14] {
    let r2: &'static [u8; 16] = match mood {
        Mood::Tool => b".WWLD..c..DLWW.c",
        _ => b".WWLD......DLWW.",
    };
    let r3: &'static [u8; 16] = match mood {
        Mood::Thinking => b"..WLL..cc..LLW.c",
        Mood::Tool => b"..WLL.cCCc.LLW.C",
        _ => b"..WLL..cc..LLW..",
    };
    let r4: &'static [u8; 16] = match mood {
        Mood::Idle => b"..WLM.cCXc.MLW..",
        Mood::Thinking => b"..WLM.cCCc.MLW..",
        Mood::Tool => b"..WLM.cXXc.MLW..",
        Mood::Happy => b"..WLM.cCXc.MLW..",
        Mood::Error => b"..WLM.cCCc.MLW..",
    };
    let r5: &'static [u8; 16] = match mood {
        Mood::Tool => b"...WMM.cC.MMW..c",
        _ => b"...WMM.cc.MMW...",
    };
    let r12: &'static [u8; 16] = match mood {
        Mood::Idle | Mood::Tool | Mood::Happy => b".......cc.......",
        Mood::Thinking => b".......DD.......",
        Mood::Error => b".......CC.......",
    };

    [
        b"................", // 0
        b".WWW........WWW.", // 1
        r2,                  // 2
        r3,                  // 3
        r4,                  // 4
        r5,                  // 5
        b"...WMMD..DMMW...", // 6
        b"....LMM..MML....", // 7
        b"....DMMccMMD....", // 8
        b".....DMDDMD.....", // 9
        b".....DMMMMD.....", // 10
        b"......DLLD......", // 11
        r12,                 // 12
        b"................", // 13
    ]
}

/// Renders the 16x14 `velox` monogram into 7 terminal lines using Unicode half-blocks.
pub fn render_avatar_lines(mood: Mood, color: bool) -> Vec<String> {
    if !color {
        let core = match mood {
            Mood::Idle => "<>",
            Mood::Thinking => "..",
            Mood::Tool => ">>",
            Mood::Happy => "++",
            Mood::Error => "!!",
        };
        return vec![
            " __          __ ".to_string(),
            format!(" \\ \\   {core}   / / "),
            "  \\ \\      / /  ".to_string(),
            "   \\ \\    / /   ".to_string(),
            "    \\ \\  / /    ".to_string(),
            "     \\ \\/ /     ".to_string(),
            "      \\__/      ".to_string(),
        ];
    }

    let grid = avatar_grid(mood);
    let mut lines = Vec::with_capacity(7);

    for pair in 0..7 {
        let top = grid[pair * 2];
        let bot = grid[pair * 2 + 1];
        let mut line = String::new();
        for x in 0..16 {
            match (pixel_rgb(top[x], mood), pixel_rgb(bot[x], mood)) {
                (None, None) => line.push(' '),
                (Some((r, g, b)), None) => {
                    line.push_str(&format!("\x1b[38;2;{r};{g};{b}m▀\x1b[0m"));
                }
                (None, Some((r, g, b))) => {
                    line.push_str(&format!("\x1b[38;2;{r};{g};{b}m▄\x1b[0m"));
                }
                (Some((tr, tg, tb)), Some((br, bg, bb))) => {
                    if (tr, tg, tb) == (br, bg, bb) {
                        line.push_str(&format!("\x1b[38;2;{tr};{tg};{tb}m█\x1b[0m"));
                    } else {
                        line.push_str(&format!(
                            "\x1b[38;2;{tr};{tg};{tb};48;2;{br};{bg};{bb}m▀\x1b[0m"
                        ));
                    }
                }
            }
        }
        lines.push(line);
    }

    lines
}

/// Tiny single-line monogram badge used in prompt headers & compact views.
pub fn mini_avatar(mood: Mood, color: bool) -> String {
    let glyph = match mood {
        Mood::Idle => "◈",
        Mood::Thinking => "◇",
        Mood::Tool => "▸",
        Mood::Happy => "◆",
        Mood::Error => "✕",
    };
    if !color {
        return glyph.to_string();
    }
    let (r, g, b) = match mood {
        Mood::Error => CORAL,
        Mood::Thinking => AMBER,
        Mood::Happy => SAGE,
        Mood::Tool => SKY,
        Mood::Idle => TERRACOTTA,
    };
    format!("\x1b[1;38;2;{r};{g};{b}m{glyph}\x1b[0m")
}

/// Smooth kinetic gradient hairline rule (ice-cyan -> cobalt -> violet).
pub fn rainbow_rule(width: usize, color: bool) -> String {
    let w = width.max(1);
    if !color {
        return "─".repeat(w);
    }
    let mut out = String::new();
    for i in 0..w {
        let t = if w > 1 {
            i as f32 / (w - 1) as f32
        } else {
            0.0
        };
        let (r, g, b) = sample_gradient(&MAC_RAINBOW, t);
        out.push_str(&format!("\x1b[38;2;{r};{g};{b}m━"));
    }
    out.push_str("\x1b[0m");
    out
}

fn sample_gradient(stops: &[(u8, u8, u8)], t: f32) -> (u8, u8, u8) {
    if stops.is_empty() {
        return (0, 0, 0);
    }
    let clamped = t.clamp(0.0, 1.0);
    let max_idx = stops.len() - 1;
    let scaled = clamped * max_idx as f32;
    let idx = scaled.floor() as usize;
    let next = (idx + 1).min(max_idx);
    let frac = scaled - idx as f32;
    let a = stops[idx];
    let b = stops[next];
    (
        (a.0 as f32 + (b.0 as f32 - a.0 as f32) * frac) as u8,
        (a.1 as f32 + (b.1 as f32 - a.1 as f32) * frac) as u8,
        (a.2 as f32 + (b.2 as f32 - a.2 as f32) * frac) as u8,
    )
}

/// Compact stacked welcome header tailored for narrow mobile SSH terminals (e.g. Termius on iPhone).
pub fn render_mobile_banner(
    version: &str,
    model: &str,
    mode: &str,
    skill_count: usize,
    tool_count: usize,
    width: usize,
    color: bool,
) -> String {
    let w = width.clamp(24, 60);
    let badge = mini_avatar(Mood::Idle, color);
    let rule = rainbow_rule(w.min(36), color);
    let short_model = if model.chars().count() > w.saturating_sub(14) {
        let mut s: String = model.chars().take(w.saturating_sub(15).max(8)).collect();
        s.push('…');
        s
    } else {
        model.to_string()
    };
    if color {
        format!(
            "\n{badge} \x1b[1;38;2;{};{};{}mvelox\x1b[0m \x1b[38;2;{};{};{}mv{version}\x1b[0m \x1b[38;2;{};{};{}m· mobile\x1b[0m\n{rule}\n\x1b[38;2;{};{};{}m{short_model}\x1b[0m \x1b[38;2;{};{};{}m· {mode} · {tool_count}t/{skill_count}s\x1b[0m\n\x1b[38;2;{};{};{}m/help · /swarm · /mobile\x1b[0m\n\n",
            CREAM.0, CREAM.1, CREAM.2,
            TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2,
            DIM.0, DIM.1, DIM.2,
            CREAM.0, CREAM.1, CREAM.2,
            MUTED.0, MUTED.1, MUTED.2,
            DIM.0, DIM.1, DIM.2,
        )
    } else {
        format!(
            "\nvelox v{version} · mobile\n{rule}\n{short_model} · {mode} · {tool_count}t/{skill_count}s\n/help · /swarm · /mobile\n\n"
        )
    }
}

/// Welcome banner pairing the sleek `velox` monogram with session metadata.
#[allow(clippy::too_many_arguments)]
pub fn render_welcome_banner(
    version: &str,
    model: &str,
    device: &str,
    quant: &str,
    cwd: &str,
    skill_count: usize,
    tool_count: usize,
    mode: &str,
    color: bool,
) -> String {
    let avatar = render_avatar_lines(Mood::Idle, color);
    let rule = rainbow_rule(28, color);

    let title = if color {
        format!(
            "\x1b[1;38;2;{};{};{}mvelox\x1b[0m \x1b[38;2;{};{};{}mv{version}\x1b[0m  \x1b[38;2;{};{};{}m·\x1b[0m  \x1b[38;2;{};{};{}mLocal coding agent · Apple Silicon\x1b[0m",
            CREAM.0, CREAM.1, CREAM.2,
            TERRACOTTA.0, TERRACOTTA.1, TERRACOTTA.2,
            DIM.0, DIM.1, DIM.2,
            MUTED.0, MUTED.1, MUTED.2,
        )
    } else {
        format!("velox v{version} · Local coding agent · Apple Silicon")
    };

    let kv = |k: &str, v: &str| -> String {
        if color {
            format!(
                "\x1b[38;2;{};{};{}m{k:<8}\x1b[0m \x1b[38;2;{};{};{}m{v}\x1b[0m",
                DIM.0, DIM.1, DIM.2, CREAM.0, CREAM.1, CREAM.2
            )
        } else {
            format!("{k:<8} {v}")
        }
    };

    let model_line = if quant.is_empty() {
        model.to_string()
    } else {
        format!("{model} ({quant})")
    };

    let short_cwd = abbreviate_home(cwd);
    let cap_line = format!("{tool_count} tools · {skill_count} skills · mode: {mode}");
    let hint = if color {
        format!(
            "\x1b[38;2;{};{};{}m/help · /swarm · /skills · /avatar · Ctrl+C exit\x1b[0m",
            MUTED.0, MUTED.1, MUTED.2
        )
    } else {
        "/help · /swarm · /skills · /avatar · Ctrl+C exit".to_string()
    };

    let right = [
        title,
        rule,
        kv("model", &model_line),
        kv("engine", &format!("metal-lm · {device}")),
        kv("cwd", &short_cwd),
        kv("harness", &cap_line),
        hint,
    ];

    let mut out = String::new();
    out.push('\n');
    for i in 0..7 {
        out.push_str("  ");
        out.push_str(&avatar[i]);
        out.push_str("   ");
        out.push_str(&right[i]);
        out.push('\n');
    }
    out.push('\n');
    out
}

/// Renders an expression gallery showing all `velox` monogram states (`velox art`).
pub fn render_art_gallery(color: bool) -> String {
    let moods = [
        Mood::Idle,
        Mood::Thinking,
        Mood::Tool,
        Mood::Happy,
        Mood::Error,
    ];
    let rendered: Vec<Vec<String>> = moods.iter().map(|m| render_avatar_lines(*m, color)).collect();

    let mut out = String::new();
    out.push('\n');
    if color {
        out.push_str(&format!(
            "  \x1b[1;38;2;{};{};{}mvelox\x1b[0m \x1b[38;2;{};{};{}m— monogram state sheet\x1b[0m\n",
            CREAM.0, CREAM.1, CREAM.2, MUTED.0, MUTED.1, MUTED.2
        ));
    } else {
        out.push_str("  velox — monogram state sheet\n");
    }
    out.push_str("  ");
    out.push_str(&rainbow_rule(84, color));
    out.push_str("\n\n");

    for row in 0..7 {
        out.push_str("  ");
        for (i, lines) in rendered.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            out.push_str(&lines[row]);
        }
        out.push('\n');
    }
    out.push('\n');
    out.push_str("  ");
    for (i, mood) in moods.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        let lbl = format!("{:^16}", mood.label());
        if color {
            let rgb = match mood {
                Mood::Idle => TERRACOTTA,
                Mood::Thinking => AMBER,
                Mood::Tool => SKY,
                Mood::Happy => SAGE,
                Mood::Error => CORAL,
            };
            out.push_str(&format!(
                "\x1b[38;2;{};{};{}m{lbl}\x1b[0m",
                rgb.0, rgb.1, rgb.2
            ));
        } else {
            out.push_str(&lbl);
        }
    }
    out.push_str("\n\n");
    out
}

pub fn abbreviate_home(path: &str) -> String {
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && let Some(rest) = path.strip_prefix(&home)
        && (rest.is_empty() || rest.starts_with('/'))
    {
        return format!("~{rest}");
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rainbow_rule_handles_zero_and_tiny_widths() {
        assert_eq!(rainbow_rule(0, false).chars().count(), 1);
        assert_eq!(rainbow_rule(1, false).chars().count(), 1);
        assert_eq!(rainbow_rule(10, false).chars().count(), 10);
        assert!(rainbow_rule(0, true).contains("\x1b[0m"));
        assert_eq!(sample_gradient(&[], 0.5), (0, 0, 0));
    }

    #[test]
    fn mobile_banner_and_gallery_handle_utf8_and_zero_width() {
        let b = render_mobile_banner("0.1.0", "模型-ééééééééééééééééééé", "ask", 3, 16, 0, false);
        assert!(b.contains("velox v0.1.0"));
        assert!(b.contains('…'));
        let g = render_art_gallery(true);
        assert!(g.contains("monogram state sheet"));
    }

    #[test]
    fn abbreviate_home_respects_path_boundary() {
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            assert_eq!(abbreviate_home(&home), "~");
            assert_eq!(abbreviate_home(&format!("{home}/dev")), "~/dev");
            assert_eq!(abbreviate_home(&format!("{home}2/dev")), format!("{home}2/dev"));
        }
    }
}

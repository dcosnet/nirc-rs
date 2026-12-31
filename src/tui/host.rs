//! What nirc-rs runs in: a plain terminal, or a multiplexer such as tmux.
//!
//! The nearest multiplexer among the parent processes decides. `$TMUX` alone
//! is no proof: tuiui sets no variable of its own and passes on what it was
//! started with, as does a terminal window opened from a tmux pane.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Terminal,
    Tmux,
    Ttmux,
    Tuiui,
    Screen,
    Zellij,
}

impl Host {
    pub fn detect() -> Self {
        Self::from_parents(parent_names()).unwrap_or_else(|| Self::from_env(|k| std::env::var(k).unwrap_or_default()))
    }

    fn from_parents(names: impl IntoIterator<Item = String>) -> Option<Self> {
        names.into_iter().find_map(|name| {
            // "tmux: server", "screen-5.0.3"
            match name.split([':', '-', ' ']).next()? {
                "tmux" => Some(Self::Tmux),
                "ttmux" => Some(Self::Ttmux),
                "tuiui" => Some(Self::Tuiui),
                "screen" | "SCREEN" => Some(Self::Screen),
                "zellij" => Some(Self::Zellij),
                _ => None,
            }
        })
    }

    /// For when the parents cannot be seen: over ssh, in a container, on
    /// systems without /proc. `$TERM` tells whether the variables are current.
    fn from_env(var: impl Fn(&str) -> String) -> Self {
        let term = var("TERM");
        let set = |k: &str| !var(k).is_empty();
        if term.starts_with("tmux") { return Self::Tmux; }
        if term.starts_with("screen") {
            return if set("TMUX") && !set("STY") { Self::Tmux } else { Self::Screen };
        }
        if set("TTMUX") { return Self::Ttmux; }
        if set("ZELLIJ") { return Self::Zellij; }
        Self::Terminal
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Tmux => "tmux",
            Self::Ttmux => "ttmux",
            Self::Tuiui => "tuiui",
            Self::Screen => "GNU screen",
            Self::Zellij => "Zellij",
        }
    }

    /// Whether 24-bit colours arrive. tmux takes them always and converts
    /// them when its terminal cannot show them; GNU screen garbles them.
    pub fn exact_colors(self) -> bool {
        self.exact_colors_from(|k| std::env::var(k).unwrap_or_default())
    }

    fn exact_colors_from(self, var: impl Fn(&str) -> String) -> bool {
        match self {
            Self::Tmux => true,
            Self::Screen => false,
            _ => {
                let term = var("TERM");
                term != "linux" && (matches!(var("COLORTERM").as_str(), "truecolor" | "24bit")
                    || ["-direct", "ghostty", "kitty", "alacritty", "foot", "wezterm"].iter().any(|t| term.contains(t)))
            }
        }
    }

    /// Which of our keys the multiplexer keeps for itself.
    pub fn key_note(self) -> Option<String> {
        match self {
            Self::Tmux => {
                let key = std::process::Command::new("tmux").args(["show-options", "-gqv", "prefix"]).output().ok()
                    .and_then(|o| String::from_utf8(o.stdout).ok()).unwrap_or_default();
                let key = key.trim().strip_prefix("C-").unwrap_or(if key.trim().is_empty() { "b" } else { "" }).to_uppercase();
                let instead = match key.as_str() {
                    "" => return None,
                    "A" => ", or use Ctrl-N",
                    "B" => ", or use /jumpback",
                    _ => "",
                };
                Some(format!("Ctrl-{key} belongs to tmux: press it twice{instead}."))
            }
            Self::Screen => Some("Ctrl-A belongs to screen: press Ctrl-A, then a, or use Ctrl-N.".into()),
            Self::Ttmux => Some("With ttmux's tmux keys Ctrl-B is taken (use /jumpback), with its screen keys Ctrl-A (use Ctrl-N).".into()),
            Self::Zellij => Some("Zellij takes Ctrl-N, Ctrl-P and Ctrl-B: use Ctrl-A and /jumpback, or press Ctrl-G to pass all keys on.".into()),
            Self::Terminal | Self::Tuiui => None,
        }
    }
}

/// Names of the parent processes, nearest first.
fn parent_names() -> Vec<String> {
    let mut names = Vec::new();
    let mut pid = std::os::unix::process::parent_id();
    while pid > 1 && names.len() < 64 {
        let Ok(stat) = std::fs::read(format!("/proc/{pid}/stat")) else { break };
        let stat = String::from_utf8_lossy(&stat).into_owned();
        // "123 (name) S 1 ...", where the name can hold anything
        let Some((head, rest)) = stat.rsplit_once(')') else { break };
        names.push(head.split_once('(').map_or("", |(_, n)| n).to_owned());
        let Some(parent) = rest.split_whitespace().nth(1).and_then(|p| p.parse().ok()) else { break };
        pid = parent;
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parents(names: &[&str]) -> Option<Host> { Host::from_parents(names.iter().map(|n| (*n).to_owned())) }
    fn env(vars: &'static [(&str, &str)]) -> Host {
        Host::from_env(|k| vars.iter().find(|(n, _)| *n == k).map_or(String::new(), |(_, v)| (*v).to_owned()))
    }

    #[test]
    fn the_nearest_multiplexer_counts() {
        assert_eq!(parents(&["bash", "tmux: server", "systemd"]), Some(Host::Tmux));
        assert_eq!(parents(&["bash", "ttmux", "bash", "tmux: server"]), Some(Host::Ttmux));
        assert_eq!(parents(&["tuiui", "tmux: server"]), Some(Host::Tuiui));
        assert_eq!(parents(&["zsh", "screen-5.0.3"]), Some(Host::Screen));
        assert_eq!(parents(&["zsh", "xterm", "screenshot"]), None);
    }

    #[test]
    fn exact_colors_where_they_arrive() {
        let ok = |h: Host, term: &str, ct: &str| h.exact_colors_from(|k| if k == "TERM" { term.into() } else { ct.into() });
        assert!(ok(Host::Terminal, "xterm-256color", "truecolor"));
        assert!(ok(Host::Terminal, "xterm-ghostty", ""), "ssh does not pass COLORTERM on");
        assert!(!ok(Host::Terminal, "xterm-256color", ""));
        assert!(!ok(Host::Terminal, "linux", "truecolor"), "text console");
        assert!(ok(Host::Tmux, "tmux-256color", "") && !ok(Host::Screen, "screen", "truecolor"));
    }

    #[test]
    fn variables_are_not_trusted_blindly() {
        assert_eq!(env(&[("TERM", "xterm-256color"), ("TMUX", "/tmp/x,1,0")]), Host::Terminal, "left over");
        assert_eq!(env(&[("TERM", "tmux-256color")]), Host::Tmux, "ssh from a pane");
        assert_eq!(env(&[("TERM", "screen-256color"), ("TMUX", "/tmp/x,1,0")]), Host::Tmux);
        assert_eq!(env(&[("TERM", "screen"), ("STY", "1.pts")]), Host::Screen);
        assert_eq!(env(&[("TERM", "xterm-256color"), ("TTMUX", "/run/x")]), Host::Ttmux);
    }
}

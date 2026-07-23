//! User variables, aliases, and key bindings — Roadmap item B7.
//!
//! Implements naim-style `/set`, `/get`, `/alias`, `/unalias`, `/bind`, `/eval`.
//! Variables are simple string key-value pairs. Aliases map a short name to a
//! full command (with `$1`, `$2`, ... positional argument substitution). Key
//! bindings map a key name (e.g. `^R`, `M-Tab`, `F5`) to a command string.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// User variable/alias/keybind store. Thread-safe via internal mutex.
#[derive(Default)]
pub struct VarStore {
    inner: Mutex<VarStoreInner>,
}

#[derive(Default)]
struct VarStoreInner {
    /// User-set variables (e.g. "nick" -> "alice").
    vars: HashMap<String, String>,
    /// Aliases: short name -> full command template.
    aliases: HashMap<String, String>,
    /// Key bindings: key name -> command string.
    bindings: HashMap<String, String>,
}

impl VarStore {
    pub fn new() -> Self {
        Self::default()
    }

    // ── Variables ───────────────────────────────────────────────

    /// Set a variable. If value is empty, the variable is removed (matching naim's
    /// `/set foo` behavior — clearing the var).
    pub fn set_var(&self, name: &str, value: &str) {
        let mut g = self.lock_or_recover();
        if value.is_empty() {
            g.vars.remove(name);
        } else {
            g.vars.insert(name.to_owned(), value.to_owned());
        }
    }

    /// Get a variable's value. Returns None if unset.
    pub fn get_var(&self, name: &str) -> Option<String> {
        self.lock_or_recover().vars.get(name).cloned()
    }

    /// List all variables as (name, value) pairs, sorted by name.
    pub fn list_vars(&self) -> Vec<(String, String)> {
        let g = self.lock_or_recover();
        let mut out: Vec<_> = g.vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    // ── Aliases ─────────────────────────────────────────────────

    /// Define an alias. `template` may contain `$1`, `$2`, ... for positional args,
    /// and `$*` for all args joined.
    pub fn set_alias(&self, name: &str, template: &str) {
        self.lock_or_recover()
            .aliases
            .insert(name.to_lowercase(), template.to_owned());
    }

    /// Remove an alias. Returns true if it existed.
    pub fn remove_alias(&self, name: &str) -> bool {
        self.lock_or_recover()
            .aliases
            .remove(&name.to_lowercase())
            .is_some()
    }

    /// Look up an alias. Returns the template, or None if not aliased.
    pub fn get_alias(&self, name: &str) -> Option<String> {
        self.lock_or_recover()
            .aliases
            .get(&name.to_lowercase())
            .cloned()
    }

    /// List all aliases as (name, template) pairs, sorted by name.
    pub fn list_aliases(&self) -> Vec<(String, String)> {
        let g = self.lock_or_recover();
        let mut out: Vec<_> = g.aliases.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Expand an alias into a full command string. `name` is the alias name, `args`
    /// are the remaining words typed by the user. Returns None if no such alias.
    ///
    /// Examples (alias "hi" = "/msg $1 hello $2"):
    ///   expand_alias("hi", &["alice", "there"]) -> "/msg alice hello there"
    ///   expand_alias("hi", &["alice"])          -> "/msg alice hello "
    ///   expand_alias("hi", &[])                  -> "/msg  hello "
    pub fn expand_alias(&self, name: &str, args: &[String]) -> Option<String> {
        let template = self.get_alias(name)?;
        Some(expand_template(&template, args))
    }

    // ── Key bindings ────────────────────────────────────────────

    /// Bind a key to a command. `key` should be normalized (see `normalize_key_name`).
    pub fn set_binding(&self, key: &str, command: &str) {
        self.lock_or_recover()
            .bindings
            .insert(normalize_key_name(key), command.to_owned());
    }

    /// Remove a key binding. Returns true if it existed.
    pub fn remove_binding(&self, key: &str) -> bool {
        self.lock_or_recover()
            .bindings
            .remove(&normalize_key_name(key))
            .is_some()
    }

    /// Look up the command bound to a key.
    pub fn get_binding(&self, key: &str) -> Option<String> {
        self.lock_or_recover()
            .bindings
            .get(&normalize_key_name(key))
            .cloned()
    }

    /// List all bindings as (key, command) pairs, sorted by key.
    pub fn list_bindings(&self) -> Vec<(String, String)> {
        let g = self.lock_or_recover();
        let mut out: Vec<_> = g.bindings.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    // ── Eval ────────────────────────────────────────────────────

    /// Expand `$var` and `${var}` references in a text string using stored variables.
    /// Unknown variables are left as-is (literally `$name`).
    ///
    /// Examples (vars: nick=alice, chan=#test):
    ///   eval("Hello $nick")        -> "Hello alice"
    ///   eval("/msg ${chan} hi")    -> "/msg #test hi"
    ///   eval("$unknown stays")     -> "$unknown stays"
    pub fn eval(&self, text: &str) -> String {
        let g = self.lock_or_recover();
        eval_vars(text, &g.vars)
    }

    /// Expand aliases AND variables in a single pass. First, if the input is a
    /// slash command and the command name is an alias, expand the alias with the
    /// provided args. Then expand `$vars` in the result.
    ///
    /// Returns the (possibly rewritten) input. If no alias matched, returns the
    /// input with `$vars` expanded.
    pub fn eval_full(&self, input: &str) -> String {
        // Try alias expansion
        let after_alias = if let Some(rest) = input.strip_prefix('/') {
            let mut parts = rest.split_whitespace();
            if let Some(name) = parts.next() {
                let args: Vec<String> = parts.map(|s| s.to_owned()).collect();
                if let Some(expanded) = self.expand_alias(name, &args) {
                    expanded
                } else {
                    input.to_owned()
                }
            } else {
                input.to_owned()
            }
        } else {
            input.to_owned()
        };

        // Then variable expansion
        self.eval(&after_alias)
    }

    // ── Persistence ─────────────────────────────────────────────

    /// Serialize all state to a TOML-serializable form for `Save`.
    pub fn to_serializable(&self) -> SerializableVarStore {
        let g = self.lock_or_recover();
        SerializableVarStore {
            vars: g.vars.clone(),
            aliases: g.aliases.clone(),
            bindings: g.bindings.clone(),
        }
    }

    /// Restore state from a serialized form.
    pub fn from_serializable(s: SerializableVarStore) -> Self {
        let store = VarStore::new();
        {
            let mut g = store.lock_or_recover();
            g.vars = s.vars;
            g.aliases = s.aliases;
            g.bindings = s.bindings;
        }
        store
    }

    /// Lock the inner mutex, recovering from poisoning instead of panicking.
    ///
    /// `VarStore::eval_full` runs on every line the user types into a channel
    /// (via `InputAction::SendMessage`). If the mutex were ever poisoned —
    /// e.g. by a panic in a prior call from another code path — the next
    /// `eval_full` would itself panic and crash the whole TUI. We extract
    /// the guard via `PoisonError::into_inner()` so a one-off panic doesn't
    /// escalate into an app-killing cascade.
    fn lock_or_recover(&self) -> std::sync::MutexGuard<'_, VarStoreInner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                tracing::warn!("VarStore mutex was poisoned by a prior panic — recovering");
                poisoned.into_inner()
            }
        }
    }
}

/// Serializable form of `VarStore` for config save/load.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SerializableVarStore {
    pub vars: HashMap<String, String>,
    pub aliases: HashMap<String, String>,
    pub bindings: HashMap<String, String>,
}

/// Expand `$1`, `$2`, ..., `$*` in a template using the provided args.
pub fn expand_template(template: &str, args: &[String]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '$' {
            match chars.peek() {
                Some('*') => {
                    chars.next();
                    out.push_str(&args.join(" "));
                }
                Some(n) if n.is_ascii_digit() => {
                    let mut num_str = String::new();
                    while let Some(&d) = chars.peek() {
                        if d.is_ascii_digit() {
                            num_str.push(d);
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    if let Ok(idx) = num_str.parse::<usize>() {
                        if idx >= 1 && idx <= args.len() {
                            out.push_str(&args[idx - 1]);
                        }
                    } else {
                        out.push('$');
                        out.push_str(&num_str);
                    }
                }
                _ => out.push('$'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Expand `$var` and `${var}` in text using a vars map.
pub fn eval_vars(text: &str, vars: &HashMap<String, String>) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                // ${var}
                if let Some(end) = text[i + 2..].find('}') {
                    let name = &text[i + 2..i + 2 + end];
                    if let Some(val) = vars.get(name) {
                        out.push_str(val);
                    } else {
                        out.push_str(&format!("${{{}}}", name));
                    }
                    i = i + 2 + end + 1;
                    continue;
                }
            } else if i + 1 < bytes.len()
                && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
            {
                // $var
                let mut j = i + 1;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                let name = &text[i + 1..j];
                if let Some(val) = vars.get(name) {
                    out.push_str(val);
                } else {
                    out.push('$');
                    out.push_str(name);
                }
                i = j;
                continue;
            }
            out.push('$');
            i += 1;
        } else {
            // Push the UTF-8 byte as-is by re-encoding from the original string
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Normalize a key name for binding lookup.
/// `^R` -> `Ctrl-R`, `M-Tab` -> `Alt-Tab`, `F5` -> `F5`.
pub fn normalize_key_name(key: &str) -> String {
    let trimmed = key.trim();
    if let Some(rest) = trimmed.strip_prefix('^') {
        // ^X -> Ctrl-X
        if let Some(c) = rest.chars().next() {
            return format!("Ctrl-{}", c.to_ascii_uppercase());
        }
    }
    if let Some(rest) = trimmed.strip_prefix("M-") {
        return format!("Alt-{}", rest);
    }
    if let Some(rest) = trimmed.strip_prefix("C-") {
        return format!("Ctrl-{}", rest);
    }
    trimmed.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_var() {
        let s = VarStore::new();
        s.set_var("nick", "alice");
        assert_eq!(s.get_var("nick").unwrap(), "alice");
    }

    #[test]
    fn set_empty_clears_var() {
        let s = VarStore::new();
        s.set_var("nick", "alice");
        s.set_var("nick", "");
        assert!(s.get_var("nick").is_none());
    }

    #[test]
    fn alias_define_and_expand() {
        let s = VarStore::new();
        s.set_alias("hi", "/msg $1 hello $2");
        let expanded = s
            .expand_alias("hi", &["alice".into(), "there".into()])
            .unwrap();
        assert_eq!(expanded, "/msg alice hello there");
    }

    #[test]
    fn alias_star_arg() {
        let s = VarStore::new();
        s.set_alias("slap", "/me slaps $* with a trout");
        let e = s
            .expand_alias("slap", &["alice".into(), "and".into(), "bob".into()])
            .unwrap();
        assert_eq!(e, "/me slaps alice and bob with a trout");
    }

    #[test]
    fn alias_missing_arg_expands_empty() {
        let s = VarStore::new();
        s.set_alias("hi", "/msg $1 hello $2");
        let e = s.expand_alias("hi", &["alice".into()]).unwrap();
        assert_eq!(e, "/msg alice hello ");
    }

    #[test]
    fn alias_case_insensitive() {
        let s = VarStore::new();
        s.set_alias("HI", "/msg #test hi");
        assert!(s.get_alias("hi").is_some());
        assert!(s.get_alias("HI").is_some());
        assert!(s.get_alias("Hi").is_some());
    }

    #[test]
    fn unalias() {
        let s = VarStore::new();
        s.set_alias("hi", "/msg #test hi");
        assert!(s.remove_alias("hi"));
        assert!(!s.remove_alias("hi"));
        assert!(s.get_alias("hi").is_none());
    }

    #[test]
    fn eval_vars_simple() {
        let mut vars = HashMap::new();
        vars.insert("nick".into(), "alice".into());
        assert_eq!(eval_vars("Hello $nick", &vars), "Hello alice");
    }

    #[test]
    fn eval_vars_braced() {
        let mut vars = HashMap::new();
        vars.insert("chan".into(), "#test".into());
        assert_eq!(eval_vars("/msg ${chan} hi", &vars), "/msg #test hi");
    }

    #[test]
    fn eval_vars_unknown_kept() {
        let vars = HashMap::new();
        assert_eq!(eval_vars("$unknown stays", &vars), "$unknown stays");
    }

    #[test]
    fn eval_vars_underscore() {
        let mut vars = HashMap::new();
        vars.insert("my_var".into(), "value".into());
        assert_eq!(eval_vars("$my_var", &vars), "value");
    }

    #[test]
    fn normalize_caret_notation() {
        assert_eq!(normalize_key_name("^R"), "Ctrl-R");
        assert_eq!(normalize_key_name("^r"), "Ctrl-R");
    }

    #[test]
    fn normalize_meta_notation() {
        assert_eq!(normalize_key_name("M-Tab"), "Alt-Tab");
    }

    #[test]
    fn normalize_ctrl_dash() {
        assert_eq!(normalize_key_name("C-R"), "Ctrl-R");
    }

    #[test]
    fn normalize_passthrough() {
        assert_eq!(normalize_key_name("F5"), "F5");
        assert_eq!(normalize_key_name("Tab"), "Tab");
    }

    #[test]
    fn binding_round_trip() {
        let s = VarStore::new();
        s.set_binding("^R", "/clear");
        assert_eq!(s.get_binding("^R").unwrap(), "/clear");
        assert_eq!(s.get_binding("Ctrl-R").unwrap(), "/clear");
        assert!(s.remove_binding("^R"));
        assert!(s.get_binding("^R").is_none());
    }

    #[test]
    fn eval_full_with_alias() {
        let s = VarStore::new();
        s.set_alias("hi", "/msg $1 hello");
        s.set_var("greeting", "hello");
        // Input: "/hi alice" -> alias expands to "/msg alice hello"
        // (no $vars in template so no further expansion)
        assert_eq!(s.eval_full("/hi alice"), "/msg alice hello");
    }

    #[test]
    fn eval_full_with_vars_only() {
        let s = VarStore::new();
        s.set_var("nick", "alice");
        assert_eq!(s.eval_full("Hello $nick"), "Hello alice");
    }

    #[test]
    fn eval_full_alias_with_var_in_template() {
        let s = VarStore::new();
        s.set_alias("greet", "/msg $1 $greeting");
        s.set_var("greeting", "hi");
        assert_eq!(s.eval_full("/greet alice"), "/msg alice hi");
    }

    #[test]
    fn list_vars_sorted() {
        let s = VarStore::new();
        s.set_var("z", "1");
        s.set_var("a", "2");
        let list = s.list_vars();
        assert_eq!(list[0].0, "a");
        assert_eq!(list[1].0, "z");
    }

    #[test]
    fn serializable_round_trip() {
        let s = VarStore::new();
        s.set_var("x", "1");
        s.set_alias("hi", "/msg #test hi");
        s.set_binding("^R", "/clear");
        let ser = s.to_serializable();
        let s2 = VarStore::from_serializable(ser);
        assert_eq!(s2.get_var("x").unwrap(), "1");
        assert_eq!(s2.get_alias("hi").unwrap(), "/msg #test hi");
        assert_eq!(s2.get_binding("^R").unwrap(), "/clear");
    }
}

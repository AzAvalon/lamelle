//! Command-line options: `--key value` (repeatable, comma-separated lists) and positional
//! arguments.

use std::collections::HashMap;

/// `--key value` options (repeatable) and positional arguments.
pub struct Args {
    opts: HashMap<String, Vec<String>>,
    pub positional: Vec<String>,
}

impl Args {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Args {
        let mut opts: HashMap<String, Vec<String>> = HashMap::new();
        let mut positional = Vec::new();
        let mut it = args.into_iter().peekable();
        while let Some(a) = it.next() {
            if let Some(k) = a.strip_prefix("--") {
                let (k, v) = match k.split_once('=') {
                    Some((k, v)) => (k.to_string(), v.to_string()),
                    None if it.peek().is_some_and(|n| !n.starts_with("--")) => {
                        (k.to_string(), it.next().unwrap())
                    }
                    None => (k.to_string(), "true".to_string()),
                };
                opts.entry(k).or_default().push(v);
            } else {
                positional.push(a);
            }
        }
        Args { opts, positional }
    }

    pub fn get(&self, k: &str) -> Option<&str> {
        self.opts.get(k).and_then(|v| v.last()).map(String::as_str)
    }

    /// Every value of a repeatable option, as given (not split at commas).
    pub fn raw(&self, k: &str) -> Vec<String> {
        self.opts.get(k).cloned().unwrap_or_default()
    }

    /// Every value of a repeatable, comma-separated option (`--slide a --slide b,c`).
    pub fn all(&self, k: &str) -> Vec<String> {
        Self::split(self.opts.get(k).into_iter().flatten())
    }

    /// The values of a comma-separated option; given twice, the last one counts (a script's
    /// defaults followed by the caller's options).
    pub fn list(&self, k: &str) -> Vec<String> {
        Self::split(self.opts.get(k).and_then(|v| v.last()))
    }

    fn split<'a>(values: impl IntoIterator<Item = &'a String>) -> Vec<String> {
        values
            .into_iter()
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(String::from)
            .collect()
    }

    pub fn num<T: std::str::FromStr>(&self, k: &str, default: T) -> T {
        self.get(k).map_or(default, |v| {
            v.parse()
                .unwrap_or_else(|_| fail(&format!("--{k}: not a number: {v}")))
        })
    }

    pub fn flag(&self, k: &str) -> bool {
        self.get(k).is_some_and(|v| v != "false" && v != "0")
    }
}

pub fn fail(msg: &str) -> ! {
    eprintln!("lamelle-bench: {msg}");
    std::process::exit(2)
}

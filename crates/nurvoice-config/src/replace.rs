use anyhow::Result;
use regex::Regex;

/// One entry of the replacement table: what the model writes -> what the user means.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub from: String,
    pub to: String,
}

pub struct Replacer {
    rules: Vec<(Regex, String)>,
}

impl Replacer {
    /// Matching is case-insensitive on word boundaries; a space in `from` also
    /// matches a hyphen or no separator, so "Git Hub" catches "Git-Hub" and "GitHub".
    pub fn new(rules: &[Rule]) -> Result<Self> {
        let mut compiled = Vec::with_capacity(rules.len());
        for r in rules {
            let words: Vec<String> = r.from.split_whitespace().map(regex::escape).collect();
            let pat = format!(r"(?i)\b{}\b", words.join(r"[\s\-]?"));
            compiled.push((Regex::new(&pat)?, r.to.clone()));
        }
        Ok(Self { rules: compiled })
    }

    pub fn apply(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (re, to) in &self.rules {
            out = re.replace_all(&out, regex::NoExpand(to)).into_owned();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(pairs: &[(&str, &str)]) -> Vec<Rule> {
        pairs.iter().map(|(f, t)| Rule { from: f.to_string(), to: t.to_string() }).collect()
    }

    #[test]
    fn replaces_variants() {
        let r = Replacer::new(&rules(&[
            ("Git Hub", "GitHub"),
            ("System D Demon", "systemd daemon"),
            ("K8", "Kubernetes"),
        ]))
        .unwrap();
        assert_eq!(r.apply("push it to Git Hub today"), "push it to GitHub today");
        assert_eq!(r.apply("the Git-Hub page"), "the GitHub page");
        assert_eq!(r.apply("restart the System-D Demon"), "restart the systemd daemon");
        assert_eq!(r.apply("on k8 nodes"), "on Kubernetes nodes");
        assert_eq!(r.apply("GitHubs"), "GitHubs");
    }
}

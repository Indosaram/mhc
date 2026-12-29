//! The user's review of the session's artifacts: agy's `/artifact`.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub enum Decision {
    Approved,
    Rejected,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Artifact {
    /// Its path under the artifact directory.
    pub name: String,
    pub decision: Option<Decision>,
    /// Whether the model has been told the decision.
    #[serde(default)]
    told: bool,
    /// Written since the last review was sent.
    fresh: bool,
}

impl Artifact {
    pub fn is_told(&self) -> bool {
        self.told
    }
}

/// The artifacts of one session, in the order they were last written.
#[derive(Debug, Default)]
pub struct Review {
    dir: PathBuf,
    artifacts: Vec<Artifact>,
}

impl Review {
    pub fn of(dir: &Path) -> io::Result<Self> {
        let mut artifacts: Vec<Artifact> = match fs::read(record(dir)) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        artifacts.retain(|artifact| dir.join(&artifact.name).is_file());
        Ok(Self {
            dir: dir.to_owned(),
            artifacts,
        })
    }

    fn save(&self) -> io::Result<()> {
        let path = record(&self.dir);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_vec(&self.artifacts)?)
    }

    /// Asks for a review of a file that was just written.
    pub fn written(&mut self, path: &Path) -> io::Result<()> {
        let name = path
            .strip_prefix(&self.dir)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned();
        self.artifacts.retain(|artifact| artifact.name != name);
        self.artifacts.push(Artifact {
            name,
            decision: None,
            told: false,
            fresh: true,
        });
        self.save()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Whether something written since the last review waits for one.
    pub fn due(&self) -> bool {
        self.artifacts.iter().any(|artifact| artifact.fresh)
    }

    /// What the line above the prompt counts.
    pub fn waiting(&self) -> usize {
        self.artifacts
            .iter()
            .filter(|artifact| artifact.fresh && artifact.decision.is_none())
            .count()
    }

    /// What is new first, in the order it was written, then the rest by name.
    pub fn listed(&self) -> Vec<Artifact> {
        let (mut listed, mut rest): (Vec<_>, Vec<_>) = self
            .artifacts
            .iter()
            .cloned()
            .partition(|artifact| artifact.fresh);
        rest.sort_by(|a, b| a.name.cmp(&b.name));
        listed.append(&mut rest);
        listed
    }

    pub fn decide(&mut self, name: &str, decision: Decision) -> io::Result<()> {
        if let Some(artifact) = self.artifacts.iter_mut().find(|a| a.name == name) {
            (artifact.decision, artifact.told) = (Some(decision), false);
        }
        self.save()
    }

    pub fn approve_rest(&mut self) -> io::Result<()> {
        for artifact in &mut self.artifacts {
            if artifact.decision.is_none() {
                (artifact.decision, artifact.told) = (Some(Decision::Approved), false);
            }
        }
        self.save()
    }

    /// Ends the review and returns what the model is told of it.
    pub fn submit(&mut self) -> io::Result<String> {
        let mut text = String::new();
        for artifact in self.listed() {
            if let Some(decision) = artifact.decision.filter(|_| !artifact.told) {
                text.push_str(&format!("[{decision:?}] {}\n", artifact.name));
            }
        }
        self.end()?;
        Ok(text)
    }

    /// Ends the review: nothing is new until the next write.
    pub fn end(&mut self) -> io::Result<()> {
        for artifact in &mut self.artifacts {
            artifact.fresh = false;
            artifact.told = artifact.decision.is_some();
        }
        self.save()
    }
}

fn record(dir: &Path) -> PathBuf {
    dir.join(".system_generated").join("review.json")
}

/// What the model is told of the comments on one file, by line.
pub fn comments(name: &str, comments: &[(usize, String)]) -> String {
    let mut text = format!("[{name}]\n");
    for (line, comment) in comments {
        text.push_str(&format!("L{line}: {comment}\n"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_review_tells_each_decision_once_and_a_new_write_asks_again() {
        let dir = tempfile::tempdir().expect("directory");
        let write = |name: &str| {
            let path = dir.path().join(name);
            fs::write(&path, "x").expect("artifact");
            Review::of(dir.path())
                .and_then(|mut review| review.written(&path))
                .expect("record");
        };
        let names = |review: &Review| -> Vec<String> {
            review.listed().into_iter().map(|a| a.name).collect()
        };
        for name in ["seven.md", "five.md", "one.md"] {
            write(name);
        }
        let mut review = Review::of(dir.path()).expect("review");
        assert_eq!((review.waiting(), review.due()), (3, true));
        review
            .decide("seven.md", Decision::Rejected)
            .expect("decide");
        assert_eq!(review.waiting(), 2);
        review.approve_rest().expect("approve");
        assert_eq!(
            review.submit().expect("submit"),
            "[Rejected] seven.md\n[Approved] five.md\n[Approved] one.md\n"
        );
        assert_eq!((review.waiting(), review.due()), (0, false));

        write("one.md");
        let mut review = Review::of(dir.path()).expect("review");
        assert_eq!(names(&review), ["one.md", "five.md", "seven.md"]);
        review.decide("one.md", Decision::Approved).expect("decide");
        assert_eq!(review.submit().expect("submit"), "[Approved] one.md\n");
    }

    #[test]
    fn comments_name_the_file_and_the_lines() {
        assert_eq!(
            comments("three.md", &[(1, "longer please".into())]),
            "[three.md]\nL1: longer please\n"
        );
    }
}

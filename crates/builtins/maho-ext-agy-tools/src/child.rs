//! What a parent session tells a child it started about its agy tools, and `finish`.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Names the file with the child's [`Assignment`].
pub const ASSIGNMENT_ENV: &str = "MHC_AGY_ASSIGNMENT";

pub const FINISH_DESCRIPTION: &str = "End your task and return its result. Only call this once you are confident the task is complete and correct.";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Assignment {
    /// The JSON schema of the result a workflow agent hands to `finish`, and where that goes.
    pub finish: Option<Finish>,
    /// The child's place in a swarm.
    #[serde(default)]
    pub seat: Option<Seat>,
    /// The agy tools the child is offered, in the order its type declares them.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Seat {
    /// The directory of the shared board.
    pub board: PathBuf,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Finish {
    pub schema: Value,
    pub result: PathBuf,
}

impl Assignment {
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_vec(self)?)
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        serde_json::from_slice(&fs::read(path)?).map_err(io::Error::other)
    }

    /// This process's own assignment, when an agy session started it with one.
    pub fn of_this_process() -> Option<Self> {
        let path = std::env::var_os(ASSIGNMENT_ENV)?;
        match Self::load(Path::new(&path)) {
            Ok(assignment) => Some(assignment),
            Err(error) => {
                maho_ext_api::diagnostic(&format!(
                    "agy: the assignment {} is unreadable: {error}",
                    Path::new(&path).display()
                ));
                None
            }
        }
    }
}

/// Whether an agy session started this process with agy's `generate_image`.
pub fn paints() -> bool {
    Assignment::of_this_process()
        .and_then(|assignment| assignment.tools)
        .is_some_and(|tools| tools.iter().any(|name| name == "generate_image"))
}

impl Finish {
    pub fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"result": self.schema},
            "required": ["result"],
        })
    }

    pub fn run(&self, args: &Value) -> Result<String, String> {
        fs::write(&self.result, args["result"].to_string())
            .map_err(|error| format!("the result was not saved: {error}"))?;
        Ok("Task is complete. Summarize what you did and do not call any more tools.".into())
    }

    /// The result the last run left, taken so the next one starts without it.
    pub fn take_result(&self) -> Option<Value> {
        let text = fs::read(&self.result).ok()?;
        // Truncated even when it cannot be removed: a stale result must not pass for a new one.
        if fs::remove_file(&self.result).is_err() {
            let _ = fs::write(&self.result, "");
        }
        serde_json::from_slice(&text).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_reaches_the_parent_once() {
        let dir = std::env::temp_dir().join(format!("agy-finish-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("dir");
        let finish = Finish {
            schema: json!({"type": "integer"}),
            result: dir.join("result.json"),
        };
        assert_eq!(finish.take_result(), None);
        finish.run(&json!({"result": 7})).expect("saved");
        assert_eq!(finish.take_result(), Some(json!(7)));
        assert_eq!(finish.take_result(), None);
        fs::remove_dir_all(dir).expect("clean");
    }
}

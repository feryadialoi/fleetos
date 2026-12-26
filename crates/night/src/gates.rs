//! stand-in until the real gates land
use serde::{Deserialize, Serialize};
use std::path::Path;
use crate::Result;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side { Ours, Theirs }
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LostKind { Name, Line, File }
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lost { pub file: String, pub side: Side, pub what: LostKind, pub text: String }
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditKind { Deleted, Ignored, Loosened, Changed }
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestEdit { pub file: String, pub test: Option<String>, pub kind: EditKind, pub before: Vec<String>, pub after: Vec<String> }
pub fn merge_loss(_: &Path, _: &str, _: &str, _: &str, _: &str) -> Result<Vec<Lost>> { Ok(vec![]) }
pub fn test_edits(_: &Path, _: &str, _: &str) -> Result<Vec<TestEdit>> { Ok(vec![]) }
pub fn protected(_: &Path, _: &str, _: &str, _: &str) -> Result<Vec<String>> { Ok(vec![]) }

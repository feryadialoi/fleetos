//! The agents of a night, as the engine sees them: a turn goes in, its end comes out.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::jail::Jail;
use crate::{Role, Usage};

/// Set when the engine must stop; every wait looks at it.
#[derive(Debug, Default)]
pub struct Stop(AtomicBool);

impl Stop {
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// One turn for the agent of `seat`. A seat keeps its agent, and so its context, from turn to
/// turn until it is released.
pub struct Turn<'a> {
    pub item: u32,
    pub role: Role,
    /// `w<item>` for a worker, `c<item>` for a checker.
    pub seat: String,
    pub dir: PathBuf,
    pub prompt: String,
    pub wall_s: u64,
    pub jail: Jail,
    /// Extra environment: the build slots.
    pub env: Vec<(String, String)>,
    /// The agent and task of this very turn, begun before a restart: wait for it, do not begin
    /// another.
    pub resume: Option<(String, String)>,
    /// Called with the agent and task as soon as the turn has begun.
    pub begun: &'a (dyn Fn(&str, &str) + Sync),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Done,
    /// The agent said `NOT DONE:`, with why.
    NotDone(String),
    /// The account is out of usage; when it resets, unix seconds, if it said.
    Limit(Option<i64>),
    /// The agent or its CLI broke: worth the same turn again.
    Broken(String),
    /// [`Stop`] was set.
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnEnd {
    pub outcome: Outcome,
    pub text: String,
    pub usage: Usage,
}

pub trait Crew: Send + Sync {
    /// Run a turn to its end. Blocks.
    fn turn(&self, turn: &Turn<'_>, stop: &Stop) -> TurnEnd;
    /// The seat's agent is no longer needed.
    fn release(&self, seat: &str);
}

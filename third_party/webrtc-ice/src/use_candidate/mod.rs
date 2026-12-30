#[cfg(test)]
mod use_candidate_test;

use stun::attributes::{AttrType, ATTR_USE_CANDIDATE};
use stun::message::*;

/// Goes with USE-CANDIDATE when the controlling agent uses the pair. An agent with the OpenUU mark also sends
/// USE-CANDIDATE with its first check of every pair, which says nothing about its choice. Only a marked peer gets it.
pub(crate) const ATTR_CHOSEN: AttrType = AttrType(0xC0F5);

/// Adds ATTR_CHOSEN when it is true.
pub(crate) struct ChosenAttr(pub(crate) bool);

impl Setter for ChosenAttr {
    fn add_to(&self, m: &mut Message) -> Result<(), stun::Error> {
        if self.0 {
            m.add(ATTR_CHOSEN, &[]);
        }
        Ok(())
    }
}

/// Represents USE-CANDIDATE attribute.
#[derive(Default)]
pub struct UseCandidateAttr;

impl Setter for UseCandidateAttr {
    /// Adds USE-CANDIDATE attribute to message.
    fn add_to(&self, m: &mut Message) -> Result<(), stun::Error> {
        m.add(ATTR_USE_CANDIDATE, &[]);
        Ok(())
    }
}

impl UseCandidateAttr {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Returns true if USE-CANDIDATE attribute is set.
    #[must_use]
    pub fn is_set(m: &Message) -> bool {
        let result = m.get(ATTR_USE_CANDIDATE);
        result.is_ok()
    }
}

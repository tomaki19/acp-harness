//! Which model does what.
//!
//! A turn runs on [`Roles`]. For a normal model every role is that one model.
//! A virtual model assigns its own model to some of them, and may add decision
//! models and an advisor.

use std::time::Duration;

use super::ModelBinding;
use super::decide::Question;
use crate::llm::UsageMeter;
use crate::config::{AdvisorConfig, Config, DecisionsConfig, VirtualModelConfig};

#[derive(Clone)]
pub struct Roles {
    /// Makes the tool calls and writes the answer.
    pub driver: ModelBinding,
    /// Summarises old messages when context is compacted.
    pub summariser: ModelBinding,
    /// Runs `task` and `research`.
    pub subagent: ModelBinding,
    /// The driver's context window, in tokens.
    pub context_budget: usize,
    /// The level the client selected for this session. `None` means the
    /// endpoint's default, which is the first advertised level. Sent only when
    /// the endpoint of the role making the request advertises levels.
    pub reasoning_effort: Option<String>,
    pub decisions: Option<DecisionRoles>,
    pub advisor: Option<AdvisorRole>,
}

/// The models that judge whether help is needed.
#[derive(Clone)]
pub struct DecisionRoles {
    pub difficulty: ModelBinding,
    pub stuck: ModelBinding,
    pub risk: ModelBinding,
    pub timeout: Duration,
    /// Sent as `reasoning_effort`, if set.
    pub reasoning_effort: Option<String>,
}

impl DecisionRoles {
    /// `None` when one of the models cannot be used.
    pub fn resolve(config: &Config, decisions: &DecisionsConfig) -> Option<Self> {
        let of = |id: &Option<String>| {
            ModelBinding::resolve(config, id.as_ref().unwrap_or(&decisions.model))
        };
        let effort = &decisions.reasoning_effort;
        Some(Self {
            difficulty: of(&decisions.difficulty)?,
            stuck: of(&decisions.stuck)?,
            risk: of(&None)?,
            timeout: Duration::from_secs(decisions.timeout_secs.max(1)),
            reasoning_effort: (!effort.is_empty()).then(|| effort.clone()),
        })
    }

    pub fn metered(mut self, meter: &UsageMeter) -> Self {
        for binding in [&mut self.difficulty, &mut self.stuck, &mut self.risk] {
            binding.client = binding.client.clone().metered(meter);
        }
        self
    }

    pub fn binding(&self, question: Question) -> &ModelBinding {
        match question {
            Question::Difficulty => &self.difficulty,
            Question::Stuck => &self.stuck,
            Question::Risk => &self.risk,
        }
    }
}

/// The model asked for help, and how often it may be asked.
#[derive(Clone)]
pub struct AdvisorRole {
    pub binding: ModelBinding,
    pub limits: AdvisorConfig,
}

impl Roles {
    /// One model that does everything.
    pub fn single(binding: ModelBinding, context_budget: usize) -> Self {
        Self {
            driver: binding.clone(),
            summariser: binding.clone(),
            subagent: binding,
            context_budget,
            reasoning_effort: None,
            decisions: None,
            advisor: None,
        }
    }

    /// Counts the tokens of every role on `meter`.
    pub fn metered(mut self, meter: &UsageMeter) -> Self {
        self.decisions = self.decisions.map(|decisions| decisions.metered(meter));
        let mut bindings = vec![&mut self.driver, &mut self.summariser, &mut self.subagent];
        bindings.extend(self.advisor.as_mut().map(|advisor| &mut advisor.binding));
        for binding in bindings {
            binding.client = binding.client.clone().metered(meter);
        }
        self
    }

    /// The roles of a subagent: one model, no decisions, and no advisor, so
    /// parallel work cannot multiply the calls to it.
    pub fn for_subagent(&self, context_budget: usize) -> Self {
        // Subagents inherit the session's reasoning level: the user picked it
        // for this conversation, not just for the driver's turns.
        let mut roles = Self::single(self.subagent.clone(), context_budget);
        roles.reasoning_effort = self.reasoning_effort.clone();
        roles
    }

    /// Resolves a definition. `None` when one of its models cannot be used.
    pub fn of_virtual(config: &Config, definition: &VirtualModelConfig) -> Option<Self> {
        let bind = |id: &str| ModelBinding::resolve(config, id);
        let or_driver = |id: &Option<String>| bind(id.as_ref().unwrap_or(&definition.driver));

        let decisions = match &definition.decisions {
            Some(decisions) => Some(DecisionRoles::resolve(config, decisions)?),
            None => None,
        };
        let advisor = match &definition.advisor {
            Some(limits) => {
                Some(AdvisorRole { binding: bind(&limits.model)?, limits: limits.clone() })
            }
            None => None,
        };
        let driver = bind(&definition.driver)?;
        Some(Self {
            summariser: or_driver(&definition.summariser)?,
            subagent: or_driver(&definition.subagent)?,
            context_budget: definition.context_budget.unwrap_or(config.limits.context_budget),
            reasoning_effort: None,
            decisions,
            advisor,
            driver,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_question_can_have_its_own_model() {
        let mut decisions = DecisionsConfig::for_model("default/general");
        decisions.stuck = Some("default/special".into());
        let roles = DecisionRoles::resolve(&Config::default(), &decisions).unwrap();
        assert_eq!(roles.binding(Question::Difficulty).model, "general");
        assert_eq!(roles.binding(Question::Stuck).model, "special");
    }
}

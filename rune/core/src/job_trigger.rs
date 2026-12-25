//! What started a job: the user, the folder watch, or a study job.

/// Why a job exists. It is stored in the job's row as the text `as_str` gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobTrigger {
    Manual,
    Watch,
    Study,
}

impl JobTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            JobTrigger::Manual => "manual",
            JobTrigger::Watch => "watch",
            JobTrigger::Study => "study",
        }
    }

    /// The trigger a caller named; anything that is not `watch` or `study` (or no name) is a
    /// manual job.
    pub fn from_arg(value: Option<&str>) -> Self {
        match value {
            Some("watch") => JobTrigger::Watch,
            Some("study") => JobTrigger::Study,
            _ => JobTrigger::Manual,
        }
    }
}

impl From<JobTrigger> for crate::events::JobTrigger {
    fn from(trigger: JobTrigger) -> Self {
        match trigger {
            JobTrigger::Manual => crate::events::JobTrigger::Manual,
            JobTrigger::Watch => crate::events::JobTrigger::Watch,
            JobTrigger::Study => crate::events::JobTrigger::Study,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_trigger_round_trips_through_its_text_and_unknown_names_are_manual() {
        for trigger in [JobTrigger::Manual, JobTrigger::Watch, JobTrigger::Study] {
            assert_eq!(JobTrigger::from_arg(Some(trigger.as_str())), trigger);
        }
        assert_eq!(JobTrigger::from_arg(None), JobTrigger::Manual);
        assert_eq!(JobTrigger::from_arg(Some("")), JobTrigger::Manual);
        assert_eq!(JobTrigger::from_arg(Some("Watch")), JobTrigger::Manual);
        assert_eq!(JobTrigger::from_arg(Some("remote")), JobTrigger::Manual);
    }
}

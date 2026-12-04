//! Validation of new declarations without rewriting historical runtime records.
use super::*;

impl ExternalTaskBlock {
    pub fn validate(&self) -> Result<()> {
        if self.reason.trim().is_empty() || self.clears_when.trim().is_empty() {
            return Err(MaccError::Validation(
                "External prerequisite requires non-empty reason and clears_when; propose a reviewed repair instead of inferring its resumption condition".into(),
            ));
        }
        if self
            .tracking_id
            .as_ref()
            .is_some_and(|id| id.trim().is_empty())
        {
            return Err(MaccError::Validation(
                "External prerequisite tracking_id must be absent or non-empty".into(),
            ));
        }
        Ok(())
    }
}

pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<ExternalTaskBlock>, D::Error> {
    let block = Option::<ExternalTaskBlock>::deserialize(deserializer)?;
    if let Some(block) = &block {
        block.validate().map_err(serde::de::Error::custom)?;
    }
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn new_prd_conditions_must_be_explicit_but_historical_records_stay_readable() {
        for condition in [
            json!({"reason":"", "clears_when":"Available"}),
            json!({"reason":"Missing environment", "clears_when":" \n"}),
            json!({"reason":"Missing environment", "clears_when":"Available", "tracking_id":" "}),
        ] {
            let task = json!({"id":"VERIFY", "blocked_on_external":condition});
            assert!(serde_json::from_value::<PrdTaskInput>(task.clone()).is_err());
            assert!(serde_json::from_value::<Task>(task).is_ok());
        }
        for condition in [
            json!(null),
            json!({"reason":"Missing environment", "clears_when":"Windows 24H2 is available"}),
        ] {
            assert!(serde_json::from_value::<PrdTaskInput>(
                json!({"id":"VERIFY", "blocked_on_external":condition})
            )
            .is_ok());
        }
    }
}

use std::fmt::Write;

use colored::Colorize;
use serde_json::Value;
use snafu::ResultExt;
use wreq::Method;

use crate::{
    claude_web_state::ClaudeWebState,
    config::{CLEWDR_CONFIG, Reason},
    error::{CheckClaudeErr, ClewdrError, WreqSnafu},
    services::account_profile,
    utils::print_out_json,
};

impl ClaudeWebState {
    /// Bootstraps the application state by initializing connections to Claude.ai
    ///
    /// This function performs the following operations:
    /// 1. Sends a request to get the bootstrap data from Claude.ai
    /// 2. Validates the cookie and account information
    /// 3. Collects capabilities and checks if the account is pro
    /// 4. Retrieves organization information
    /// 5. Checks for account flags (restrictions, warnings, bans)
    ///
    /// # Returns
    /// * `Result<(), ClewdrError>` - Success or an error with details about cookie validity
    ///
    /// # Errors
    /// Upstream HTTP failures, or a bootstrap response showing the account is
    /// banned, restricted or otherwise unusable.
    ///
    /// # Panics
    /// If the configured endpoint cannot be joined with the bootstrap path,
    /// which would mean the endpoint itself is malformed.
    pub async fn bootstrap(&mut self) -> Result<(), ClewdrError> {
        let end_point = self
            .endpoint
            .join("api/bootstrap")
            .map_err(|e| ClewdrError::Whatever {
                message: format!("Parse URL error: {e}"),
                source: Some(Box::new(e)),
            })?;
        let res = self
            .build_request(Method::GET, &end_point)
            .send()
            .await
            .context(WreqSnafu {
                msg: "Failed to bootstrap",
            })?
            .check_claude()
            .await?;
        let bootstrap = res.json::<Value>().await.context(WreqSnafu {
            msg: "Failed to parse bootstrap response",
        })?;
        print_out_json(&bootstrap, "bootstrap_res.json");
        if bootstrap["account"].is_null() {
            return Err(Reason::Null.into());
        }
        let memberships =
            bootstrap["account"]["memberships"]
                .as_array()
                .ok_or(ClewdrError::UnexpectedNone {
                    msg: "Failed to get memberships from bootstrap",
                })?;
        let membership = memberships
            .iter()
            .find(|m| {
                m["organization"]["capabilities"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|c| c.as_str() == Some("chat")))
            })
            .ok_or(ClewdrError::UnexpectedNone {
                msg: "Failed to find a valid organization in bootstrap",
            })?;
        let boot_acc_info =
            membership["organization"]
                .as_object()
                .ok_or(ClewdrError::UnexpectedNone {
                    msg: "Failed to find a valid organization in bootstrap",
                })?;
        let email = bootstrap["account"]["email_address"]
            .as_str()
            .map(str::trim)
            .filter(|email| !email.is_empty());
        self.capabilities = boot_acc_info["capabilities"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.as_str())
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // What the panel shows for this account: the address the bootstrap names
        // and the plan its organization is on. Recorded before the free-skip so
        // a free account is described too; an answer without them records nothing.
        let subscription =
            subscription_from_bootstrap(&self.capabilities, &bootstrap["account"], membership);
        if let Some(cookie) = &self.cookie {
            account_profile::record("claude", &cookie.cookie, email, subscription.as_deref());
        }
        if !self.is_pro() && CLEWDR_CONFIG.load().skip_non_pro {
            return Err(Reason::Free.into());
        }
        let mut w = String::new();
        writeln!(
            w,
            "[{}]\nemail: {}\ncapabilities: {}",
            self.cookie.as_ref().unwrap().cookie.mask().green(),
            email.unwrap_or_default().blue(),
            self.capabilities.join(", ").blue()
        )?;

        self.resolve_organization(w).await
    }

    /// Second half of the bootstrap: pick the organization to use and record
    /// its UUID.
    ///
    /// `w` carries the account summary accumulated so far, which
    /// [`Self::check_flags`] logs alongside any account warnings.
    ///
    /// # Errors
    /// Upstream HTTP failures, no chat-capable organization in the response, or
    /// an account flagged as unusable.
    ///
    /// # Panics
    /// If the configured endpoint cannot be joined with the organizations path,
    /// which would mean the endpoint itself is malformed.
    async fn resolve_organization(&mut self, w: String) -> Result<(), ClewdrError> {
        let end_point = self
            .endpoint
            .join("api/organizations")
            .expect("Url parse error");
        let res = self
            .build_request(Method::GET, &end_point)
            .send()
            .await
            .context(WreqSnafu {
                msg: "Failed to get organizations",
            })?
            .check_claude()
            .await?;
        let ret_json = res.json::<Value>().await.context(WreqSnafu {
            msg: "Failed to parse organizations response",
        })?;
        print_out_json(&ret_json, "org.json");
        let acc_info = ret_json
            .as_array()
            .and_then(|a| {
                a.iter()
                    .filter(|v| {
                        v.get("capabilities")
                            .and_then(|c| c.as_array())
                            .is_some_and(|c| c.iter().any(|c| c.as_str() == Some("chat")))
                    })
                    .max_by_key(|v| {
                        v.get("capabilities")
                            .and_then(|c| c.as_array())
                            .map(std::vec::Vec::len)
                            .unwrap_or_default()
                    })
            })
            .ok_or(ClewdrError::UnexpectedNone {
                msg: "Failed to find a valid organization in response",
            })?;

        Self::check_flags(acc_info, w)?;

        let u =
            acc_info
                .get("uuid")
                .and_then(|u| u.as_str())
                .ok_or(ClewdrError::UnexpectedNone {
                    msg: "Failed to find UUID in organization response",
                })?;
        self.org_uuid = Some(u.to_string());
        Ok(())
    }

    /// Checks if the account has any restrictions, warnings or bans
    ///
    /// Examines the account flags to determine if the account can be used:
    /// - For banned accounts, returns an error immediately
    /// - For restricted accounts, checks expiration time and may return error based on config
    /// - For warned accounts, may skip based on configuration settings
    ///
    /// # Arguments
    /// * `acc_info` - Account information JSON containing active flags
    ///
    /// # Returns
    /// * `Result<(), ClewdrError>` - Ok if the account can be used, or error with reason
    fn check_flags(acc_info: &Value, mut w: String) -> Result<(), ClewdrError> {
        let Some(active_flags) = acc_info.get("active_flags").and_then(|a| a.as_array()) else {
            return Ok(());
        };
        let now = chrono::Utc::now();
        let flag_time = active_flags
            .iter()
            .filter_map(|f| {
                let r#type = f["type"].as_str()?;
                let expire = f["expires_at"].as_str()?;
                let expire = chrono::DateTime::parse_from_rfc3339(expire).ok()?;
                if now > expire {
                    return None;
                }
                Some((r#type, expire))
            })
            .collect::<Vec<_>>();

        let banned = flag_time.iter().any(|(f, _)| f.contains("banned"));
        let find_flag = |flag: &str| {
            flag_time
                .iter()
                .filter(|(f, _)| f.contains(flag))
                .max_by_key(|(_, expire)| expire.timestamp())
                .copied()
        };
        let restricted = find_flag("restricted");
        let second = find_flag("second_warning");
        let first = find_flag("first_warning");

        for (f, t) in flag_time {
            let hours = t.to_utc() - now;
            writeln!(w, "{}: expire in {} hours", f.red(), hours.num_hours())?;
        }
        if banned {
            writeln!(
                w,
                "{}",
                "Your account is banned, please use another account.".red()
            )?;
            print!("{w}");
            return Err(Reason::Banned.into());
        }
        if !w.is_empty() {
            print!("{w}");
        }
        if let Some((_, expire)) = restricted {
            if CLEWDR_CONFIG.load().skip_restricted {
                return Err(Reason::Restricted(expire.timestamp()).into());
            }
        } else if let Some((_, expire)) = second {
            if CLEWDR_CONFIG.load().skip_second_warning {
                return Err(Reason::Restricted(expire.timestamp()).into());
            }
        } else if let Some((_, expire)) = first {
            if CLEWDR_CONFIG.load().skip_first_warning {
                return Err(Reason::Restricted(expire.timestamp()).into());
            }
        } else if CLEWDR_CONFIG.load().skip_normal_pro {
            return Err(Reason::NormalPro.into());
        }
        Ok(())
    }
}

/// The plan a Claude account is on, from the fields `api/bootstrap` answers
/// with.
///
/// The organization's `capabilities` name the plan (`claude_max`, `claude_pro`,
/// and `raven` with a `raven_type` for the Team and Enterprise plans); the
/// `rate_limit_tier` field carries the Max multiplier (`default_claude_max_20x`);
/// a `seat_tier` names a plan when the capabilities do not. `Free` is the answer
/// only for an organization whose capability list is there and names no plan at
/// all.
#[must_use]
pub fn subscription_from_bootstrap(
    capabilities: &[String],
    account: &Value,
    membership: &Value,
) -> Option<String> {
    let organization = membership.get("organization");
    let rate_limit_tier = field(membership, "rate_limit_tier")
        .or_else(|| organization.and_then(|org| field(org, "rate_limit_tier")))
        .or_else(|| field(account, "rate_limit_tier"));
    let seat_tier = field(membership, "seat_tier").or_else(|| field(account, "seat_tier"));
    let raven_type = organization.and_then(|org| field(org, "raven_type"));
    subscription_of(capabilities, rate_limit_tier, raven_type, seat_tier)
}

/// A string field of a bootstrap object, trimmed; absent and blank both mean
/// "the site did not say".
fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|found| !found.is_empty())
}

/// The plan as the site names it, from the capability list and tier fields.
///
/// `rate_limit_tier` refines a Max account with its multiplier (`Max 20x`) and
/// answers on its own when the capabilities do not name a plan; the codename
/// `raven` in it says nothing about the plan and yields nothing.
#[must_use]
pub fn subscription_of(
    capabilities: &[String],
    rate_limit_tier: Option<&str>,
    raven_type: Option<&str>,
    seat_tier: Option<&str>,
) -> Option<String> {
    let caps: Vec<String> = capabilities
        .iter()
        .map(|capability| capability.trim().to_ascii_lowercase())
        .collect();
    let has = |needle: &str| caps.iter().any(|capability| capability == needle);
    let contains = |needle: &str| caps.iter().any(|capability| capability.contains(needle));
    let plan = if has("claude_max") || has("max") {
        "max"
    } else if has("claude_pro") || has("pro") {
        "pro"
    } else if has("claude_team") || has("team") {
        "team"
    } else if has("raven") {
        match raven_type.map(str::to_ascii_lowercase).as_deref() {
            Some("enterprise") => "enterprise",
            Some("team") => "team",
            _ => "",
        }
    } else if contains("enterprise") {
        "enterprise"
    } else {
        ""
    };
    let tier = tier_label(rate_limit_tier);
    if plan == "max" {
        return Some(match tier {
            Some(label) if label.starts_with("Max") => label,
            _ => "Max".to_string(),
        });
    }
    if let Some(label) = named_plan(plan) {
        return Some(label.to_string());
    }
    if let Some(label) = tier {
        return Some(label);
    }
    if let Some(label) = seat_tier.and_then(seat_plan) {
        return Some(label);
    }
    // A capability that says the account is on a paid plan this code cannot
    // name — `raven` without a type, a subscription word it has never seen — is
    // still not a free account, so nothing is claimed rather than "Free".
    if contains("pro")
        || contains("max")
        || contains("enterprise")
        || contains("team")
        || has("raven")
    {
        return None;
    }
    caps.iter()
        .any(|capability| capability == "chat")
        .then(|| "Free".to_string())
}

/// The four plans a capability name can stand for.
fn named_plan(plan: &str) -> Option<&'static str> {
    match plan {
        "max" => Some("Max"),
        "pro" => Some("Pro"),
        "team" => Some("Team"),
        "enterprise" => Some("Enterprise"),
        _ => None,
    }
}

/// `default_claude_max_20x` → `Max 20x`, `default_claude_pro` → `Pro`,
/// `default_raven_enterprise` → `Enterprise`. A value whose first meaningful
/// word is not a plan name yields nothing rather than a made-up label.
fn tier_label(rate_limit_tier: Option<&str>) -> Option<String> {
    let words: Vec<String> = rate_limit_tier?
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty() && !matches!(*word, "default" | "claude" | "ai" | "raven"))
        .map(str::to_string)
        .collect();
    let plan = named_plan(words.first()?)?;
    let mut label = plan.to_string();
    for word in &words[1..] {
        label.push(' ');
        label.push_str(word);
    }
    Some(label)
}

/// `team_standard` → `Team`: a seat tier names a plan and a seat level, and
/// only the plan half belongs on the panel.
fn seat_plan(seat_tier: &str) -> Option<String> {
    let lower = seat_tier.trim().to_ascii_lowercase();
    let plan = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|part| !part.is_empty())?;
    named_plan(plan).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn caps(list: &[&str]) -> Vec<String> {
        list.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn a_personal_max_account_keeps_the_multiplier_the_site_names() {
        let membership = json!({
            "seat_tier": null,
            "organization": {"capabilities": ["chat", "claude_max"], "rate_limit_tier": "default_claude_max_20x"}
        });
        let account = json!({"email_address": "m@example.test"});
        assert_eq!(
            subscription_from_bootstrap(&caps(&["chat", "claude_max"]), &account, &membership)
                .as_deref(),
            Some("Max 20x")
        );
        let only_caps = json!({"organization": {"capabilities": ["chat", "claude_max"]}});
        assert_eq!(
            subscription_from_bootstrap(&caps(&["chat", "claude_max"]), &account, &only_caps)
                .as_deref(),
            Some("Max")
        );
    }

    #[test]
    fn a_pro_account_is_read_from_its_capability() {
        let membership = json!({"organization": {"capabilities": ["chat", "claude_pro"]}});
        let account = json!({"email_address": "p@example.test"});
        assert_eq!(
            subscription_from_bootstrap(&caps(&["chat", "claude_pro"]), &account, &membership)
                .as_deref(),
            Some("Pro")
        );
    }

    #[test]
    fn a_free_account_is_not_called_paid() {
        let membership = json!({"organization": {"capabilities": ["chat"]}});
        let account = json!({"email_address": "f@example.test"});
        assert_eq!(
            subscription_from_bootstrap(&caps(&["chat"]), &account, &membership).as_deref(),
            Some("Free")
        );
        // Nothing said at all is not an answer about the plan.
        assert_eq!(subscription_of(&[], None, None, None), None);
    }

    #[test]
    fn a_raven_organization_needs_its_type_to_name_the_plan() {
        let enterprise = json!({
            "organization": {"capabilities": ["chat", "raven"], "raven_type": "enterprise"}
        });
        let account = json!({});
        assert_eq!(
            subscription_from_bootstrap(&caps(&["chat", "raven"]), &account, &enterprise)
                .as_deref(),
            Some("Enterprise")
        );
        let team =
            json!({"organization": {"capabilities": ["chat", "raven"], "raven_type": "team"}});
        assert_eq!(
            subscription_from_bootstrap(&caps(&["chat", "raven"]), &account, &team).as_deref(),
            Some("Team")
        );
        // `raven` alone is a codename, not a plan name.
        let untyped = json!({"organization": {"capabilities": ["chat", "raven"]}});
        assert_eq!(
            subscription_from_bootstrap(&caps(&["chat", "raven"]), &account, &untyped),
            None
        );
        assert_eq!(
            subscription_of(&caps(&["chat", "raven"]), Some("default_raven"), None, None),
            None
        );
    }

    #[test]
    fn a_seat_tier_names_the_plan_when_the_capabilities_do_not() {
        assert_eq!(
            subscription_of(&caps(&["chat"]), None, None, Some("team_standard")).as_deref(),
            Some("Team")
        );
        assert_eq!(
            subscription_of(&caps(&["chat"]), None, None, Some("enterprise_standard")).as_deref(),
            Some("Enterprise")
        );
        // A seat level without a plan in front is not a plan.
        assert_eq!(
            subscription_of(&caps(&["chat"]), None, None, Some("standard")).as_deref(),
            Some("Free")
        );
    }

    #[test]
    fn unknown_tier_spellings_are_not_dressed_up_as_plans() {
        assert_eq!(tier_label(Some("default_mystery")), None);
        assert_eq!(
            tier_label(Some("default_claude_pro")).as_deref(),
            Some("Pro")
        );
        assert_eq!(
            tier_label(Some("default_raven_enterprise")).as_deref(),
            Some("Enterprise")
        );
        assert_eq!(
            subscription_of(
                &caps(&["chat", "claude_pro"]),
                Some("default_mystery"),
                None,
                None
            )
            .as_deref(),
            Some("Pro")
        );
        assert_eq!(
            subscription_of(&[], Some("default_mystery"), None, None),
            None
        );
    }
}

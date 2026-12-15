//! The instructions a thread's model sees after nanocode's own system prompt.
//!
//! They are, in order: the brain's base prompt (whose workspace line depends
//! on whether hands are on), the Code Mode tool instructions, the hand
//! instructions when hands are on, and the
//! deployment's custom system prompt, set in the Console, when it is not
//! empty. The custom prompt is last because it is the most specific. Each part
//! is separated by a horizontal rule, as the sandbox composes its prompt.

/// The brain's built-in prompt, with a `{workspace}` line [`base`] fills in.
const BASE: &str = include_str!("prompts/base.md");

const NO_WORKSPACE: &str = "You run as a hosted agent, not in a sandbox. You have no shell, filesystem, workspace, repository checkout, or package manager, and you cannot run commands or read or write local files. Guidance about editing files, running terminal commands, applying patches, or working in a repository does not apply here.";

const HAND_WORKSPACE: &str = "You run as a hosted agent, not in a sandbox. You have no shell, filesystem, or repository checkout of your own; for that work, check out a hand (see [Hands]), a Linux machine for this conversation, and work there. Guidance about editing files, running terminal commands, applying patches, or working in a repository applies to work on the hand.";

/// The brain's built-in prompt for a thread with or without hands.
pub fn base(hands: bool) -> String {
    BASE.trim().replace(
        "{workspace}",
        if hands { HAND_WORKSPACE } else { NO_WORKSPACE },
    )
}

const SEPARATOR: &str = "\n\n---\n\n";

/// The Console's custom system prompt, normalized: `None` when it is unset or
/// blank, so an empty prompt adds nothing.
pub fn custom(prompt: Option<&str>) -> Option<String> {
    prompt
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .map(str::to_owned)
}

/// The instructions for a thread.
pub fn compose(
    custom: Option<&str>,
    hands: bool,
    as_of: Option<&str>,
    bot_credentials: bool,
) -> String {
    let base = base(hands);
    let cutoff = as_of.map(|as_of| {
        format!(
            "[Point-in-time cutoff]\n\
             This session is pinned to {as_of}. Treat {as_of} as the current date/time, \
             ignore any later date reported by the harness environment, and do not rely on \
             knowledge of events after {as_of}. Available connectors are restricted to data \
             before {as_of}."
        )
    });
    let mut parts = vec![
        base.as_str(),
        centaur_codemode_protocol::tools::INSTRUCTIONS,
    ];
    if bot_credentials {
        parts.push(centaur_codemode_protocol::tools::CREDENTIALS_INSTRUCTIONS);
    }
    if hands {
        parts.push(crate::hands::INSTRUCTIONS);
    }
    if let Some(cutoff) = cutoff.as_deref() {
        parts.push(cutoff);
    }
    if let Some(custom) = custom {
        parts.push(custom);
    }
    parts.join(SEPARATOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_custom_prompts_add_nothing() {
        for blank in [None, Some(""), Some("  \n\t")] {
            assert_eq!(custom(blank), None);
        }
        assert_eq!(custom(Some("  Be terse.\n")), Some("Be terse.".to_owned()));
        assert_eq!(
            compose(None, false, None, false),
            format!(
                "{}\n\n---\n\n{}",
                base(false),
                centaur_codemode_protocol::tools::INSTRUCTIONS
            )
        );
    }

    #[test]
    fn the_custom_prompt_follows_the_base_and_the_tools() {
        let composed = compose(Some("Be terse."), false, None, false);
        let base = composed.find("[Identity]").unwrap();
        let connectors = composed.find("[Connectors]").unwrap();
        let tools = composed
            .find(centaur_codemode_protocol::tools::INSTRUCTIONS)
            .unwrap();
        let custom = composed.find("Be terse.").unwrap();
        assert!(base < connectors && connectors < tools && tools < custom);
        assert!(composed.ends_with("---\n\nBe terse."));
    }

    #[test]
    fn hands_instructions_follow_the_tools_and_precede_the_custom_prompt() {
        let composed = compose(Some("Be terse."), true, None, false);
        let tools = composed
            .find(centaur_codemode_protocol::tools::INSTRUCTIONS)
            .unwrap();
        let hands = composed.find(crate::hands::INSTRUCTIONS).unwrap();
        let custom = composed.find("Be terse.").unwrap();
        assert!(tools < hands && hands < custom);
        assert!(!compose(None, false, None, false).contains(crate::hands::INSTRUCTIONS));
    }

    #[test]
    fn bot_credentials_instructions_appear_only_when_enabled() {
        let with = compose(Some("Be terse."), false, None, true);
        let without = compose(Some("Be terse."), false, None, false);
        let tools = with
            .find(centaur_codemode_protocol::tools::INSTRUCTIONS)
            .unwrap();
        let creds = with
            .find(centaur_codemode_protocol::tools::CREDENTIALS_INSTRUCTIONS)
            .unwrap();
        let custom = with.find("Be terse.").unwrap();
        assert!(tools < creds && creds < custom);
        assert!(!without.contains(centaur_codemode_protocol::tools::CREDENTIALS_INSTRUCTIONS));
    }

    /// The base prompt says the model has no machine unless hands are on, and
    /// points at the hand when they are.
    #[test]
    fn the_workspace_line_follows_hands() {
        assert!(!BASE.contains(NO_WORKSPACE) && BASE.contains("{workspace}"));
        let without = compose(None, false, None, false);
        assert!(without.contains(NO_WORKSPACE) && !without.contains("[Hands]"));
        let with = compose(None, true, None, false);
        assert!(with.contains(HAND_WORKSPACE) && with.contains("[Hands]"));
        assert!(!with.contains("{workspace}") && !with.contains(NO_WORKSPACE));
    }

    #[test]
    fn as_of_cutoff_appears_in_composed_prompt() {
        let composed = compose(
            Some("Be terse."),
            false,
            Some("2025-06-15T00:00:00Z"),
            false,
        );
        assert!(composed.contains("[Point-in-time cutoff]"));
        assert!(composed.contains("2025-06-15T00:00:00Z"));
        assert!(!compose(None, false, None, false).contains("[Point-in-time cutoff]"));
    }
}

//! The instructions a thread's model sees after nanocode's own system prompt.
//!
//! They are, in order: the brain's base prompt, the Code Mode tool
//! instructions, the hand tool instructions when hands are on, and the
//! deployment's custom system prompt, set in the Console, when it is not
//! empty. The custom prompt is last because it is the most specific. Each part
//! is separated by a horizontal rule, as the sandbox composes its prompt.

/// The brain's built-in prompt.
pub const BASE: &str = include_str!("prompts/base.md");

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
pub fn compose(custom: Option<&str>, hands: bool) -> String {
    let mut parts = vec![BASE.trim(), centaur_codemode_protocol::tools::INSTRUCTIONS];
    if hands {
        parts.push(crate::hands::INSTRUCTIONS);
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
            compose(None, false),
            format!(
                "{}\n\n---\n\n{}",
                BASE.trim(),
                centaur_codemode_protocol::tools::INSTRUCTIONS
            )
        );
    }

    #[test]
    fn the_custom_prompt_follows_the_base_and_the_tools() {
        let composed = compose(Some("Be terse."), false);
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
        let composed = compose(Some("Be terse."), true);
        let tools = composed
            .find(centaur_codemode_protocol::tools::INSTRUCTIONS)
            .unwrap();
        let hands = composed.find(crate::hands::INSTRUCTIONS).unwrap();
        let custom = composed.find("Be terse.").unwrap();
        assert!(tools < hands && hands < custom);
        assert!(!compose(None, false).contains(crate::hands::INSTRUCTIONS));
    }
}

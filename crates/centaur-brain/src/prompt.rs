//! The instructions a thread's model sees after nanocode's own system prompt.
//!
//! They are, in order: the brain's base prompt, the Code Mode tool
//! instructions, and the thread's prompt, which its first turn pins: the
//! Console skills listed for the turn's principal, then the deployment's custom
//! system prompt, set in the Console, when it is not empty. The custom prompt
//! is last because it is the most specific. Each part is separated by a
//! horizontal rule, as the sandbox composes its prompt.

use serde::Deserialize;

/// The brain's built-in prompt.
pub const BASE: &str = include_str!("prompts/base.md");

const SEPARATOR: &str = "\n\n---\n\n";

/// At most this many skills are listed; the rest stay searchable.
const MAX_LISTED_SKILLS: usize = 100;
/// A listed description is cut to this many characters.
const MAX_SKILL_DESCRIPTION_CHARS: usize = 300;

/// A Console skill a turn lists, as api-rs submits it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
}

/// The Console's custom system prompt, normalized: `None` when it is unset or
/// blank, so an empty prompt adds nothing.
pub fn custom(prompt: Option<&str>) -> Option<String> {
    prompt
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .map(str::to_owned)
}

/// The prompt a thread's first turn pins: the listed skills, then the custom
/// system prompt. `None` when there is neither.
pub fn thread(skills: &[Skill], custom: Option<&str>) -> Option<String> {
    let skills = listed_skills(skills);
    let parts: Vec<&str> = skills.as_deref().into_iter().chain(custom).collect();
    (!parts.is_empty()).then(|| parts.join(SEPARATOR))
}

/// The skills section, or `None` when no skill is listed.
fn listed_skills(skills: &[Skill]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut section = String::from(
        "[Console skills]\n\
         |These Console skills are available. When a task matches one, read it with \
         `tools.centaur_skills.read({ identifier: \"<name>\" })` and follow it before acting. \
         Other skills may still be found with `tools.centaur_skills.search`.",
    );
    for skill in skills.iter().take(MAX_LISTED_SKILLS) {
        let description = skill
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let description = match description.char_indices().nth(MAX_SKILL_DESCRIPTION_CHARS) {
            Some((end, _)) => format!("{}…", &description[..end]),
            None => description,
        };
        section.push_str(&format!("\n- {}: {description}", skill.name.trim()));
    }
    Some(section)
}

/// The instructions for a thread, given the prompt it pinned.
pub fn compose(thread: Option<&str>) -> String {
    let mut parts = vec![BASE.trim(), centaur_codemode_protocol::tools::INSTRUCTIONS];
    if let Some(thread) = thread {
        parts.push(thread);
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
            compose(None),
            format!(
                "{}\n\n---\n\n{}",
                BASE.trim(),
                centaur_codemode_protocol::tools::INSTRUCTIONS
            )
        );
    }

    fn skill(name: &str, description: &str) -> Skill {
        Skill {
            name: name.to_owned(),
            description: description.to_owned(),
        }
    }

    #[test]
    fn a_thread_prompt_lists_skills_before_the_custom_prompt() {
        assert_eq!(thread(&[], None), None);
        assert_eq!(thread(&[], Some("Be terse.")).as_deref(), Some("Be terse."));

        let skills = [
            skill("incident-triage", "Triage an\n  incident."),
            skill("weekly-report", "Write the weekly report."),
        ];
        let prompt = thread(&skills, Some("Be terse.")).unwrap();
        let (listed, custom) = prompt.split_once(SEPARATOR).unwrap();
        assert!(listed.starts_with("[Console skills]\n"));
        assert!(listed.contains("tools.centaur_skills.read"));
        assert!(listed.ends_with(
            "\n- incident-triage: Triage an incident.\n- weekly-report: Write the weekly report."
        ));
        assert_eq!(custom, "Be terse.");
        assert_eq!(
            thread(&skills, None).as_deref(),
            Some(listed),
            "without a custom prompt the thread's prompt is the skills alone"
        );
    }

    #[test]
    fn listed_skills_are_bounded() {
        let long = "x".repeat(MAX_SKILL_DESCRIPTION_CHARS + 10);
        let skills: Vec<Skill> = (0..MAX_LISTED_SKILLS + 5)
            .map(|index| skill(&format!("skill-{index}"), &long))
            .collect();
        let prompt = thread(&skills, None).unwrap();
        assert_eq!(
            prompt.lines().filter(|line| line.starts_with("- ")).count(),
            MAX_LISTED_SKILLS
        );
        let cut = format!("{}…", "x".repeat(MAX_SKILL_DESCRIPTION_CHARS));
        assert!(
            prompt
                .lines()
                .nth(2)
                .unwrap()
                .ends_with(&format!(": {cut}"))
        );
    }

    #[test]
    fn the_custom_prompt_follows_the_base_and_the_tools() {
        let composed = compose(Some("Be terse."));
        let base = composed.find("[Identity]").unwrap();
        let connectors = composed.find("[Connectors]").unwrap();
        let tools = composed
            .find(centaur_codemode_protocol::tools::INSTRUCTIONS)
            .unwrap();
        let custom = composed.find("Be terse.").unwrap();
        assert!(base < connectors && connectors < tools && tools < custom);
        assert!(composed.ends_with("---\n\nBe terse."));
    }
}

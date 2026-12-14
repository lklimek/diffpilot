//! The `judge_work` prompt: `prompts/judge_work.md` around the input's data block (plan §B.2). Untrusted titles and
//! texts appear only inside that block.

use contracts::agent::judge_work::JudgeWorkInput;
use contracts::common::LlmLanguage;

use super::RankError;
use crate::prompts::translated_technical_terms;

/// The template; language instructions are filled before the data block is inserted.
pub(super) const TEMPLATE: &str = include_str!("../../../../../prompts/judge_work.md");
pub(super) const NEUTRAL_INSTRUCTIONS: &str = "Assess each pull request independently using only its own entry. Do not mention, compare or use other entries. Explain the PR's significance and next repository action without assuming a reader's role, priorities, permissions or ownership. Return no merge suggestions.";
pub(super) const PUBLIC_CONTEXT: &str = "The source batch contains only public pull request facts and catalogues verified from public repositories.";
const DATA: &str = "{{data}}";
const LANGUAGE: &str = "{{language}}";

/// The prompt of one judge job whose texts are written in `language`.
pub(super) fn render(input: &JudgeWorkInput, language: LlmLanguage) -> Result<String, RankError> {
    Ok(instructions(language)?.replacen(DATA, &input.data_block()?, 1))
}

/// The exact language-specific instructions used both for rendering and for the shared profile.
pub(super) fn instructions(language: LlmLanguage) -> Result<String, crate::prompts::PromptError> {
    let name = match language {
        LlmLanguage::En => "English",
        LlmLanguage::Pl => "Polish (polski)",
        LlmLanguage::Ru => "Russian (русский)",
    };
    Ok(TEMPLATE.replace(LANGUAGE, name).replace(
        "{{translated_technical_terms}}",
        &translated_technical_terms(language)?,
    ))
}

/// Prefixes the shared repository-only constraints to the same validated, fenced input.
pub(super) fn render_neutral(
    input: &JudgeWorkInput,
    language: LlmLanguage,
    confirmed_public: bool,
) -> Result<String, RankError> {
    let standard = render(input, language)?;
    Ok(if confirmed_public {
        format!("{PUBLIC_CONTEXT}\n{NEUTRAL_INSTRUCTIONS}\n{standard}")
    } else {
        format!("{NEUTRAL_INSTRUCTIONS}\n{standard}")
    })
}

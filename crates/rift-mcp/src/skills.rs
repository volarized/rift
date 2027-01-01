//! The generated Rift skill served through the MCP Skills extension.

use rmcp::ErrorData;
use rmcp::model::{
    ReadResourceResult, ResourceContents, Skill, SkillFrontmatter, SkillResource, SkillResources,
    skill_name_from_uri,
};

use crate::skill::{SKILL_DESCRIPTION, SKILL_NAME, SkillForm, generate};

const SKILL_URI: &str = "skill://rift/SKILL.md";

fn generated() -> String {
    generate(&crate::schema::tool_listing(), SkillForm::Installed)
        .unwrap_or_else(|error| unreachable!("the served tools generate the Rift skill: {error}"))
}

pub(crate) fn entry() -> Skill {
    let skill_md = generated();
    Skill::new(
        SKILL_URI,
        SkillFrontmatter::new(SKILL_NAME, SKILL_DESCRIPTION),
        SkillResources::Files(vec![SkillResource::from_bytes(
            SKILL_URI,
            skill_md.as_bytes(),
        )]),
    )
}

pub(crate) fn get(uri: &str) -> Result<Skill, ErrorData> {
    if uri != SKILL_URI {
        return Err(ErrorData::invalid_params(unpublished_message(uri), None));
    }
    Ok(entry())
}

fn unpublished_message(uri: &str) -> String {
    format!("no skill is published at \"{}\"", rift_core::excerpt(uri))
}

/// Keeps the address bounded when rmcp refuses a skill URI before calling the handler.
pub(crate) fn bounded_uri_refusal(message: &str) -> Option<String> {
    let uri = message.strip_suffix(" is not the uri of a SKILL.md")?;
    skill_name_from_uri(uri)
        .is_none()
        .then(|| unpublished_message(uri))
}

pub(crate) fn read(uri: &str) -> Option<ReadResourceResult> {
    if uri != SKILL_URI {
        return None;
    }
    Some(ReadResourceResult::new(vec![
        ResourceContents::text(generated(), uri).with_mime_type("text/markdown"),
    ]))
}

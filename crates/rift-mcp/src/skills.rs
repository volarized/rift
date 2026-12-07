//! The generated Rift skill served through the MCP Skills extension.

use rmcp::ErrorData;
use rmcp::model::{
    ReadResourceResult, ResourceContents, Skill, SkillFrontmatter, SkillResource, SkillResources,
};

use crate::skill::{GeneratedSkill, SKILL_DESCRIPTION, SKILL_NAME, SkillForm, generate};

const SKILL_URI: &str = "skill://rift/SKILL.md";
const TOOLS_URI: &str = "skill://rift/references/tools.md";

fn generated() -> GeneratedSkill {
    generate(&crate::schema::tool_listing(), SkillForm::Installed)
        .unwrap_or_else(|error| unreachable!("the served tools generate the Rift skill: {error}"))
}

pub(crate) fn entry() -> Skill {
    let generated = generated();
    Skill::new(
        SKILL_URI,
        SkillFrontmatter::new(SKILL_NAME, SKILL_DESCRIPTION),
        SkillResources::Files(vec![
            SkillResource::from_bytes(SKILL_URI, generated.skill_md.as_bytes()),
            SkillResource::from_bytes(TOOLS_URI, generated.tools_md.as_bytes()),
        ]),
    )
}

pub(crate) fn get(uri: &str) -> Result<Skill, ErrorData> {
    if uri != SKILL_URI {
        return Err(ErrorData::invalid_params(
            format!("no skill is published at {uri:?}"),
            None,
        ));
    }
    Ok(entry())
}

pub(crate) fn read(uri: &str) -> Option<ReadResourceResult> {
    let text = match uri {
        SKILL_URI => generated().skill_md,
        TOOLS_URI => generated().tools_md,
        _ => return None,
    };
    Some(ReadResourceResult::new(vec![
        ResourceContents::text(text, uri).with_mime_type("text/markdown"),
    ]))
}

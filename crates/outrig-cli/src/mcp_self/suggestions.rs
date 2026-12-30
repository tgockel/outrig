use serde::Serialize;

use crate::image_setup::render::{BaseImage, Family, McpServer};

pub const SUGGESTIONS_NOTE: &str = concat!(
    "suggestions only -- incomplete starting points; ",
    "pick any base image or MCP server that fits",
);

#[derive(Debug, Clone, Serialize)]
pub struct SuggestionList<T> {
    pub note: &'static str,
    pub items: Vec<T>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BaseImageSuggestion {
    pub image: &'static str,
    pub family: &'static str,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpServerSuggestion {
    pub name: &'static str,
    pub description: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<&'static [&'static str]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_config: Option<std::collections::BTreeMap<&'static str, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launcher_available: Option<bool>,
    pub curated_recipe: bool,
    pub guidance: &'static str,
    pub host_env: &'static [&'static str],
}

pub fn list_base_images() -> SuggestionList<BaseImageSuggestion> {
    SuggestionList {
        note: SUGGESTIONS_NOTE,
        items: BaseImage::ALL
            .iter()
            .copied()
            .map(|base| BaseImageSuggestion {
                image: base.as_str(),
                family: family_name(base.family()),
                reason: base.description(),
            })
            .collect(),
    }
}

pub fn list_mcp_server_suggestions() -> SuggestionList<McpServerSuggestion> {
    let mut items: Vec<McpServerSuggestion> = McpServer::ALL
        .iter()
        .copied()
        .map(|server| McpServerSuggestion {
            name: server.as_str(),
            description: server.description(),
            image: Some(server.image_name()),
            view: Some("primary"),
            args: Some(server.args()),
            image_config: Some(server.image_config()),
            dockerfile: server.dockerfile(),
            launcher_available: Some(outrig::container::enter::is_available()),
            curated_recipe: true,
            guidance: "This is a primary-view sidecar recipe used by `outrig image add`. \
                       Put image_config under [images.<image>] and image/view/args under \
                       [images.<primary>.mcp.<name>]; write dockerfile when supplied. \
                       The named image-config makes OutRig pull or build the sidecar. \
                       Requires the embedded outrig-enter launcher: if launcher_available is false, \
                       use a launcher-enabled build or select no MCP servers. Keep MCP packages out \
                       of the primary image (which must provide git for the git server).",
            host_env: &[],
        })
        .collect();
    items.push(McpServerSuggestion {
        name: "shell",
        description: "Shell execution MCP server for running commands inside the OutRig container.",
        image: None,
        view: None,
        args: None,
        image_config: None,
        dockerfile: None,
        launcher_available: None,
        curated_recipe: false,
        guidance: "OutRig supports arbitrary MCP server commands. Coding containers usually need \
                   shell execution; choose a server image or install a real shell MCP package, then \
                   declare it in `[images.<name>.mcp]`.",
        host_env: &[],
    });
    SuggestionList {
        note: SUGGESTIONS_NOTE,
        items,
    }
}

fn family_name(family: Family) -> &'static str {
    match family {
        Family::Debian => "debian",
        Family::Alpine => "alpine",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_carry_suggestions_note() {
        assert_eq!(list_base_images().note, SUGGESTIONS_NOTE);
        assert_eq!(list_mcp_server_suggestions().note, SUGGESTIONS_NOTE);
    }

    #[test]
    fn curated_suggestions_are_complete_sidecar_recipes() {
        let suggestions = list_mcp_server_suggestions();
        for server in McpServer::ALL {
            let recipe = suggestions
                .items
                .iter()
                .find(|item| item.name == server.as_str())
                .unwrap();
            assert_eq!(recipe.image, Some(server.image_name()));
            assert_eq!(recipe.view, Some("primary"));
            assert_eq!(recipe.args, Some(server.args()));
            assert_eq!(recipe.image_config, Some(server.image_config()));
            assert_eq!(recipe.dockerfile, server.dockerfile());
            assert_eq!(
                recipe.launcher_available,
                Some(outrig::container::enter::is_available())
            );
            let json = serde_json::to_value(recipe).unwrap();
            assert!(json.get("install").is_none());
            assert!(json.get("command").is_none());
        }
    }

    #[test]
    fn mcp_suggestions_include_shell_guidance() {
        let suggestions = list_mcp_server_suggestions();
        let shell = suggestions
            .items
            .iter()
            .find(|suggestion| suggestion.name == "shell")
            .expect("shell suggestion");
        assert!(!shell.curated_recipe);
        assert!(shell.guidance.contains("arbitrary MCP server commands"));
    }
}

mod native;
mod webgal;

pub use native::{
    NativeDocument, NativeLanguage, NativeSceneSyntax, NativeToken, NativeTokenKind,
    SourceLineIndex, format_native_source, is_native_dotted_command, is_native_structured_command,
    native_child_command_argument_names, native_command_argument_names, native_expanded_fields,
    native_stage_property_names, native_text_argument_names, native_text_voice_allowed,
    native_tokens, parse_native_document, parse_native_scenes,
};
pub(crate) use native::{collect_action_reads, eiyashou_semantic_diagnostics};
pub use webgal::{WebGalLanguage, parse_webgal, parse_webgal_report};

use std::path::Path;
use std::sync::Arc;

use crate::ParseReport;

/// One scene produced from a source file.
///
/// Compatibility languages normally return a single unnamed scene and keep
/// deriving its name from the file path. Eiyashou `.shou` files name every
/// scene in source and can therefore return more than one item.
#[derive(Debug, Clone, Default)]
pub struct ParsedScene {
    pub name: Option<String>,
    pub report: ParseReport,
}

/// Converts one authoring-language syntax into keine's language-neutral IR.
///
/// Language integrations stop at `ParseReport`; the runtime only consumes the
/// resulting `Action` list and never depends on source syntax.
pub trait ScriptLanguage: Send + Sync {
    fn name(&self) -> &'static str;
    fn extensions(&self) -> &'static [&'static str];
    fn parse(&self, source: &str) -> ParseReport;

    fn parse_scenes(&self, source: &str) -> Vec<ParsedScene> {
        vec![ParsedScene {
            name: None,
            report: self.parse(source),
        }]
    }

    fn supports(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                self.extensions()
                    .iter()
                    .any(|candidate| extension.eq_ignore_ascii_case(candidate))
            })
    }
}

#[derive(Clone)]
pub struct ScriptLanguageRegistry {
    languages: Vec<Arc<dyn ScriptLanguage>>,
}

impl Default for ScriptLanguageRegistry {
    fn default() -> Self {
        Self::new().with(WebGalLanguage).with(NativeLanguage)
    }
}

impl ScriptLanguageRegistry {
    pub fn new() -> Self {
        Self {
            languages: Vec::new(),
        }
    }

    pub fn with(mut self, language: impl ScriptLanguage + 'static) -> Self {
        self.register(language);
        self
    }

    pub fn register(&mut self, language: impl ScriptLanguage + 'static) {
        self.languages.push(Arc::new(language));
    }

    pub(crate) fn select(&self, name: &str) -> Option<Self> {
        self.languages
            .iter()
            .find(|language| language.name().eq_ignore_ascii_case(name))
            .map(|language| Self {
                languages: vec![language.clone()],
            })
    }

    pub fn language_for(&self, path: &Path) -> Option<&dyn ScriptLanguage> {
        self.languages
            .iter()
            .find(|language| language.supports(path))
            .map(AsRef::as_ref)
    }

    pub fn supports(&self, path: &Path) -> bool {
        self.language_for(path).is_some()
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.languages.iter().map(|language| language.name())
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.languages.retain(|language| keep(language.name()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StoryLanguage;

    impl ScriptLanguage for StoryLanguage {
        fn name(&self) -> &'static str {
            "Story"
        }

        fn extensions(&self) -> &'static [&'static str] {
            &["story"]
        }

        fn parse(&self, _source: &str) -> ParseReport {
            ParseReport::default()
        }
    }

    #[test]
    fn registry_can_add_languages_without_runtime_changes() {
        let registry = ScriptLanguageRegistry::default().with(StoryLanguage);

        assert_eq!(
            registry
                .language_for(Path::new("start.txt"))
                .unwrap()
                .name(),
            "WebGAL"
        );
        assert_eq!(
            registry
                .language_for(Path::new("chapter.story"))
                .unwrap()
                .name(),
            "Story"
        );
        assert!(registry.language_for(Path::new("notes.md")).is_none());
        assert_eq!(
            registry
                .language_for(Path::new("chapter.shou"))
                .unwrap()
                .name(),
            "keine"
        );
    }
}

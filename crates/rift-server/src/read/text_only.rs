//! Read refusals for configured languages without built-in syntax.

use rift_error::{RiftError, errors};
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress};
use rift_protocol::language::ShippedLanguage;
use rift_protocol::mcp_flows::FlowEndpoint;
use rift_protocol::symbol_read::SymbolCandidatesParams;

use super::ReadService;
use rift_protocol::read::ReadWarning;

impl ReadService {
    /// Refuses a call when each of its `requests` reads a configured language served as text.
    /// A mixed request keeps a warning for each language served as text.
    ///
    /// # Errors
    /// Returns `read_text_only` for the first request, and a path that two languages select.
    pub fn require_syntax_of_any(
        &self,
        requests: &[SymbolCandidatesParams],
    ) -> Result<Vec<ReadWarning>, RiftError> {
        let mut refusal = None;
        let mut warnings = Vec::new();
        let mut readable = false;
        for request in requests {
            let read = self.require_syntax(Some(&request.fqdn), request.source.as_ref());
            match read {
                Ok(()) => readable = true,
                Err(error) if error.slug() == errors::server::read_text_only::SLUG => {
                    let warning = ReadWarning::CapabilityUnavailable {
                        detail: error.to_string(),
                    };
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                    refusal.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        if !readable && let Some(error) = refusal {
            return Err(error);
        }
        Ok(warnings)
    }

    /// Refuses syntax reads of a configured language served as text. Examines only the
    /// selected path or language entry, without walking files or starting an engine.
    pub(crate) fn require_syntax(
        &self,
        symbol: Option<&SymbolAddress>,
        source: Option<&SourceAddress>,
    ) -> Result<(), RiftError> {
        if source.is_some_and(|source| source.namespace() != SourceNamespace::Local) {
            return Ok(());
        }
        let policy = self.index.language_policy();
        let language = if let Some(SourceTarget::Path(path)) = source.map(SourceAddress::target) {
            policy.language_for_path(std::path::Path::new(path))?
        } else {
            let Some(language) = symbol.map(SymbolAddress::language) else {
                return Ok(());
            };
            if ShippedLanguage::of(&language).is_some() {
                return Ok(());
            }
            let identity = language.identity_segment();
            policy
                .languages()
                .iter()
                .find(|entry| entry.identity() == identity)
        };
        if let Some(language) = language.filter(|entry| entry.enabled() && !entry.has_syntax()) {
            return errors::server::read_text_only()
                .language(language.identity())
                .fail();
        }
        Ok(())
    }

    /// Checks a flow endpoint before the walk asks a language server for claims.
    ///
    /// # Errors
    /// Refuses a configured language served as text or an ambiguous file selection.
    pub fn require_endpoint_syntax(&self, endpoint: &FlowEndpoint) -> Result<(), RiftError> {
        match endpoint {
            FlowEndpoint::Symbol(symbol) => self.require_syntax(Some(symbol), None),
            FlowEndpoint::Selection(selected) => {
                self.require_syntax(Some(&selected.fqdn), selected.source.as_ref())
            }
            FlowEndpoint::Source(source) => self.require_syntax(None, Some(source)),
        }
    }
}

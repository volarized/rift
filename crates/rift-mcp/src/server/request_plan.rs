//! A package request keeps its checkout and dependency publication together.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rift_error::{RiftError, errors};
use rift_protocol::context::ReadContext as ToolContext;
use rift_protocol::error as wire;
use rift_protocol::read::SearchScope;

use super::{
    ANSWER_READS, AnswerReads, RequestDeadline, ResolvedWorkspace, RiftMcp, StoreRead, candidates,
    moving_tree_failure, refuse_moved_tree,
};
use crate::output::ToolFailure;

pub(super) struct RepositoryRequestPlan {
    pub(super) server: RiftMcp,
    pub(super) context: ToolContext,
    publication: ResolvedWorkspace,
    pub(super) answer: rift_protocol::context::AnswerContext,
    _activity: Option<crate::repository_http::RepositoryRequestActivity>,
}

tokio::task_local! {
    pub(super) static PACKAGE_CONTEXT_OMITTED: bool;
    static SELECTED_PUBLICATION: (PathBuf, ResolvedWorkspace);
}

pub(super) fn publication_for(root: &Path) -> Option<ResolvedWorkspace> {
    SELECTED_PUBLICATION
        .try_with(|(selected, publication)| (selected == root).then(|| publication.clone()))
        .ok()
        .flatten()
}

pub(super) struct ServiceRequestPlan {
    selection: rift_search::sparql::RetrievalSelection,
    service: u64,
    plan: Arc<RepositoryRequestPlan>,
}

tokio::task_local! { pub(super) static SERVICE_PLANS: Vec<ServiceRequestPlan>; }

pub(super) fn service_plan(
    selection: &rift_search::sparql::RetrievalSelection,
) -> Option<Arc<RepositoryRequestPlan>> {
    SERVICE_PLANS
        .try_with(|plans| {
            plans
                .iter()
                .find(|held| held.selection.same_service(selection))
                .map(|held| Arc::clone(&held.plan))
        })
        .ok()
        .flatten()
}

pub(super) fn service_contexts() -> Vec<rift_protocol::query::QueryServiceContext> {
    SERVICE_PLANS
        .try_with(|plans| {
            plans
                .iter()
                .map(|held| rift_protocol::query::QueryServiceContext {
                    service: held.service,
                    context: held.plan.answer.clone(),
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn select_service_contexts(
    query: rift_search::sparql::GraphQuery,
) -> rift_search::sparql::GraphQuery {
    query.with_retrieval_contexts(|selection| {
        service_plan(selection).map(|plan| plan.context.clone())
    })
}

/// A service can read a different checkout with its own accepted settings.
pub(super) fn append_service_settings(key: &mut Vec<u8>) -> Result<(), serde_json::Error> {
    SERVICE_PLANS
        .try_with(|plans| {
            let mut seen = std::collections::BTreeSet::new();
            for service in plans {
                let plan = &service.plan;
                if seen.insert(&plan.server.root) {
                    let settings = plan
                        .publication
                        .published
                        .configuration
                        .accepted
                        .as_ref()
                        .ok();
                    serde_json::to_writer(&mut *key, &(service.service, settings))?;
                }
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
}

impl RepositoryRequestPlan {
    /// The answer already names the selected commit. Resolving a branch
    /// again could read a later commit under the original label.
    pub(super) fn revision(
        &self,
    ) -> Result<Option<rift_protocol::revision::Revision>, ToolFailure> {
        use rift_protocol::revision::Revision;

        if self.context.staged() {
            return Ok(Some(Revision::staged()));
        }
        self.answer
            .commit
            .as_deref()
            .map(Revision::commit)
            .transpose()
            .map_err(candidates::read_failure)
    }

    pub(super) async fn run<T>(&self, answer: impl std::future::Future<Output = T>) -> T {
        PACKAGE_CONTEXT_OMITTED
            .scope(
                false,
                SELECTED_PUBLICATION
                    .scope((self.server.root.clone(), self.publication.clone()), answer),
            )
            .await
    }
}

impl RiftMcp {
    pub(crate) fn follow_repository(
        &self,
        repository: std::sync::Weak<crate::repository_http::RepositoryWorkspaceRegistry>,
    ) {
        let _ = self.repository.set(repository);
    }

    pub(super) async fn plan_query_services(
        &self,
        params: &rift_protocol::query::QueryParams,
        context: Option<&ToolContext>,
        deadline: RequestDeadline,
    ) -> Result<Vec<ServiceRequestPlan>, ToolFailure> {
        let omitted = PACKAGE_CONTEXT_OMITTED
            .try_with(|omitted| *omitted)
            .unwrap_or(false);
        let query = rift_search::sparql::GraphQuery::parse(
            &params.query,
            &rift_search::sparql::GraphLimits::default(),
        )
        .map_err(candidates::read_failure)?
        .with_default_lacking_worktree(omitted)
        .with_default_context(context);
        let planned = |selection: &rift_search::sparql::RetrievalSelection| {
            selection.context.as_ref().is_some_and(|context| {
                context.package().is_some()
                    || context.revision().is_some()
                    || selection.flow_from.is_some()
                    || selection.flow_to.is_some()
            })
        };
        if !query.retrieval_requests().iter().any(planned) {
            return Ok(Vec::new());
        }
        // Only a package needs the configured scope to choose its checkout.
        // A directed flow always reads its selected files locally.
        let query = if query.retrieval_requests().iter().any(|selection| {
            selection
                .context
                .as_ref()
                .is_some_and(|context| context.package().is_some())
        }) {
            let publication = self
                .published_for_answer(wire::ErrorPhase::Read, deadline, StoreRead::Unread)
                .await?;
            query.with_default_scope(
                &publication
                    .published
                    .configuration
                    .search_configuration()
                    .default_scope,
            )
        } else {
            query
        };
        let mut plans = Vec::new();
        for (service, selection) in query.retrieval_requests().iter().enumerate() {
            let Some(context) = selection.context.as_ref().filter(|_| planned(selection)) else {
                continue;
            };
            if context.package().is_some()
                && selection.context_lacks_worktree
                && selection.request.scope != SearchScope::Global
            {
                self.require_package_worktree().await?;
            }
            let plan = self
                .package_request_plan(
                    context,
                    context.package().is_some() && selection.context_lacks_worktree,
                    deadline,
                )
                .await?;
            plans.push(ServiceRequestPlan {
                selection: selection.clone(),
                service: service as u64 + 1,
                plan: Arc::new(plan),
            });
        }
        Ok(plans)
    }

    /// Whether `query`, under a package, also reads files of the project. A search that names
    /// no scope reads the `[search] default_scope` that `rift.toml` holds now, as the query
    /// itself does: the last publication can be older than an edit of that file.
    pub(super) async fn package_query_reads_project(
        &self,
        query: rift_search::sparql::GraphQuery,
    ) -> Result<bool, ToolFailure> {
        let root = self.root.clone();
        let default_scope = self
            .lanes
            .read
            .run("query scope", move || {
                Ok(crate::validation::ConfigurationState::accept(&root)
                    .search_configuration()
                    .default_scope)
            })
            .await
            .map_err(candidates::read_failure)?;
        let query = query.with_default_scope(&default_scope);
        // A service without its own context reads the one of the whole query.
        let reads_project = query.retrieval_requests().iter().any(|service| {
            service.context.is_none() && service.request.scope != SearchScope::Global
        });
        Ok(reads_project || !query.reads_release_alone())
    }

    pub(super) async fn require_package_worktree(&self) -> Result<(), ToolFailure> {
        let root = self.root.clone();
        let refusal = self
            .lanes
            .read
            .run("query worktree", move || {
                Ok(crate::context::AddressWorktrees::of(&root)
                    .map(|listed| listed.context_required()))
            })
            .await
            .map_err(candidates::read_failure)?;
        match refusal {
            Some(refusal) => Err(candidates::read_failure(refusal)),
            None => Ok(()),
        }
    }

    pub(super) async fn package_request_plan(
        &self,
        context: &ToolContext,
        lacks_worktree: bool,
        deadline: RequestDeadline,
    ) -> Result<RepositoryRequestPlan, ToolFailure> {
        let root = self.root.clone();
        let listed = Arc::new(
            self.lanes
                .read
                .run("package worktrees", move || {
                    crate::context::Checkouts::of(&root)
                })
                .await
                .map_err(candidates::read_failure)?,
        );
        let names = listed.package_worktrees(context, lacks_worktree);
        let automatic = lacks_worktree && names.len() > 1;
        let mut unloaded = Vec::new();
        let mut unread = Vec::new();
        for name in names {
            let selected = context.clone().with_worktree(name);
            let checkouts = Arc::clone(&listed);
            let requested = selected.clone();
            let revisions = crate::context::QueryRevisions::current();
            let candidate = self
                .lanes
                .read
                .run("package checkout", move || {
                    revisions.resolve_in(&checkouts, &requested)
                })
                .await;
            let candidate = match candidate {
                Ok(candidate) => candidate,
                Err(error) if automatic => {
                    warn_candidate(&selected, &error);
                    unread.push(format!("{} ({error})", selected.worktree().as_str()));
                    continue;
                }
                Err(error) => return Err(candidates::read_failure(error)),
            };
            let candidate = self
                .package_candidate(&listed, candidate, automatic, deadline)
                .await;
            let candidate = match candidate {
                Ok(Some(candidate)) => candidate,
                Ok(None) => {
                    unloaded.push(selected.worktree().as_str().to_owned());
                    continue;
                }
                Err(error) if automatic => {
                    warn_candidate(&selected, &error);
                    unread.push(format!("{} ({error})", selected.worktree().as_str()));
                    continue;
                }
                Err(error) => return Err(error),
            };
            if !automatic {
                return Ok(candidate);
            }
            match package_is_locked(&candidate.publication, &selected) {
                Ok(true) => return Ok(candidate),
                Ok(false) => {}
                Err(error) => warn_candidate(&selected, &error),
            }
        }
        Err(candidates::read_failure(
            errors::server::read_selection()
                .operation("package context selection")
                .detail(format!(
                    "no selected checkout locks {}; not loaded: {}; could not be read: {}",
                    context.value(),
                    unloaded.join(", "),
                    unread.join(", ")
                ))
                .error(),
        ))
    }

    async fn package_candidate(
        &self,
        listed: &crate::context::Checkouts,
        resolved: crate::context::ResolvedContext,
        retained_only: bool,
        deadline: RequestDeadline,
    ) -> Result<Option<RepositoryRequestPlan>, ToolFailure> {
        let root = resolved.profile().map_or_else(
            || resolved.folder().to_path_buf(),
            |profile| profile.root.clone(),
        );
        let (server, activity) = if listed.serves(&root) {
            (self.clone(), None)
        } else if let Some(registry) = self.repository.get().and_then(std::sync::Weak::upgrade) {
            match registry
                .package_workspace(&root, retained_only, deadline)
                .await
            {
                Ok(Some((server, activity))) => (server, Some(activity)),
                Ok(None) => {
                    warn_candidate(
                        resolved.context(),
                        &"workspace is not loaded or is stopping",
                    );
                    return Ok(None);
                }
                Err(refusal) => {
                    return Err(candidates::read_failure(
                        crate::repository_http::package_refusal(refusal),
                    ));
                }
            }
        } else if self.repository.get().is_none()
            && resolved.package().is_none()
            && resolved.profile().is_none()
            && matches!(resolved.reads(), crate::context::ContextReads::Commit(_))
        {
            // A standalone server shares Git objects with the other checkouts.
            // Resolution already pinned the commit in the requested worktree.
            (self.clone(), None)
        } else {
            return Ok(None);
        };
        let publication = if resolved.package().is_none()
            && matches!(resolved.reads(), crate::context::ContextReads::Commit(_))
        {
            server
                .revision_for_snapshot(deadline, StoreRead::Unread)
                .await?
        } else {
            let publication = ANSWER_READS
                .scope(
                    AnswerReads::default(),
                    server.published_for_answer(
                        wire::ErrorPhase::Read,
                        deadline,
                        StoreRead::Unread,
                    ),
                )
                .await?;
            publication
                .published
                .configuration
                .accepted_for_tool(wire::ErrorPhase::Read)?;
            if let Some(refusal) = &publication.current_tree_refusal {
                return Err(candidates::read_failure(refusal.as_ref().clone()));
            }
            server
                .with_known_dependency_context(publication, deadline)
                .await?
        };
        Ok(Some(RepositoryRequestPlan {
            server,
            context: resolved.context().clone(),
            publication,
            answer: resolved.answer(),
            _activity: activity,
        }))
    }

    pub(super) async fn pinned_publication(
        &self,
        mut selected: ResolvedWorkspace,
        read: StoreRead,
        deadline: RequestDeadline,
    ) -> Result<ResolvedWorkspace, ToolFailure> {
        loop {
            let changed = self.validation.changed.notified();
            let landed = self.lexical.landed();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.stores_ready(&mut selected, read).await {
                return Ok(selected);
            }
            if self.validation.observed_epoch() != selected.published.epoch {
                return Err(candidates::read_failure(refuse_moved_tree(
                    "package search",
                )));
            }
            tokio::select! {
                () = crate::blocking::request_ended() => {
                    return Err(candidates::read_failure(errors::server::read_cancelled().error()));
                }
                () = changed => {},
                () = landed => {},
                () = tokio::time::sleep_until(deadline.at()) => {
                    return Err(moving_tree_failure("package search"));
                }
            }
        }
    }
}

fn warn_candidate(context: &ToolContext, error: &dyn std::fmt::Display) {
    rift_tracing::warn!(component = "search", checkout = %context.value(), %error, "a package context could not be read");
}

fn package_is_locked(
    publication: &ResolvedWorkspace,
    context: &ToolContext,
) -> Result<bool, RiftError> {
    let Some(package) = context.package() else {
        return Ok(false);
    };
    let (owner, requested) = rift_protocol::identity::candidate_context(Some(context))?;
    let dependencies = publication.published.reads.dependency_context();
    let configuration = publication.published.configuration.global_configuration();
    let registry = configuration.registries.for_manager(package.manager());
    let recorded = dependencies.entries().iter().any(|entry| {
        entry.manager == package.manager()
            && entry.name == package.name()
            && entry.availability == rift_protocol::dependencies::PackageAvailability::Canonical
            && entry.version.as_deref() == Some(package.version())
    });
    Ok(recorded
        && dependencies
            .select_release_origin(
                &owner.address_namespace(),
                registry.as_ref(),
                requested.as_ref(),
            )
            .map_err(|reason| {
                errors::server::read_unavailable()
                    .operation("package context selection")
                    .detail(format!("{reason:?}"))
                    .error()
            })?
            .is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::request_plan;
    use crate::validation::ConfigurationState;
    use rift_index::WorkspaceIndexLimits;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    async fn request_plan_fixture(root: &Path, version: &str) -> TestResult<RiftMcp> {
        std::fs::create_dir_all(root)?;
        crate::server::hermetic_workspace(root, "")?;
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        std::fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname='app'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n[dependencies]\ndemo='={version}'\n"
            ),
        )?;
        std::fs::write(
            root.join("Cargo.lock"),
            format!(
                "version = 3\n[[package]]\nname = 'app'\nversion = '1.0.0'\ndependencies = ['demo']\n[[package]]\nname = 'demo'\nversion = '{version}'\nsource = 'registry+https://github.com/rust-lang/crates.io-index'\ndependencies = ['leaf']\n[[package]]\nname = 'leaf'\nversion = '{version}'\nsource = 'registry+https://github.com/rust-lang/crates.io-index'\n"
            ),
        )?;
        Ok(RiftMcp::build_settled(root, WorkspaceIndexLimits::default()).await?)
    }

    #[tokio::test]
    async fn search_and_flow_plans_keep_the_head_of_the_query() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        crate::server::hermetic_workspace(root, "[global]\nenabled = false\n")?;
        std::fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
        rift_history::fixture::commit_all(root, "add lantern");
        let server =
            RiftMcp::build_settled_unwatched(root, WorkspaceIndexLimits::default()).await?;
        let context = ToolContext::parse("worktree=.&revision=HEAD")?;
        let params = rift_protocol::query::QueryParams {
            query: "SELECT ?symbol { SERVICE :search { ?hit :pattern 'lantern'; \
                    :target 'symbol'; :symbol ?symbol } SERVICE :flows { ?flow :context 'revision=HEAD'; \
                    :from <rift://symbol/rust/app#lantern>; :steps ?step . ?step :value ?symbol } }"
                .to_owned(),
            ..Default::default()
        };
        crate::context::QueryRevisions::scope(async {
            let (_, answer) = server.call_context(Some(&context)).await?;
            std::fs::write(root.join("lib.rs"), "pub fn harbor() {}\n")?;
            rift_history::fixture::commit_all(root, "rename lantern to harbor");
            let plans = server
                .plan_query_services(&params, Some(&context), server.request_deadline().await)
                .await?;
            assert_eq!(plans.len(), 2);
            for service in plans {
                assert_eq!(service.plan.answer.commit, answer.commit);
            }
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn a_package_plan_keeps_its_publication_and_rejects_another_checkout() -> TestResult {
        let directory = tempfile::tempdir()?;
        let first = request_plan_fixture(&directory.path().join("first"), "1.0.0").await?;
        let second = request_plan_fixture(&directory.path().join("second"), "2.0.0").await?;
        let context = ToolContext::parse("worktree=.&package=pkg:cargo/demo@1.0.0")?;
        let deadline = first.request_deadline().await;
        let plan = first
            .package_request_plan(&context, false, deadline)
            .await?;
        let retained = Arc::clone(&plan.publication.published);
        let replacement = Arc::clone(&second.published.read().await.current);
        first.published.write().await.current = Arc::clone(&replacement);
        plan.run(async {
            let selected = first
                .published_workspace(wire::ErrorPhase::Read, deadline, StoreRead::Unread)
                .await?;
            assert!(Arc::ptr_eq(&selected.published, &retained));
            assert!(request_plan::publication_for(&second.root).is_none());
            assert!(package_is_locked(&selected, &context)?);
            let leaf = rift_protocol::identity::SymbolNamespace::registry_package(
                "cargo",
                "crates.io",
                "leaf",
            )?;
            let dependencies =
                selected
                    .published
                    .reads
                    .read_context(&SearchScope::Global, None, &[])?;
            let (revision, _) = dependencies
                .select_release_origin(&leaf.address_namespace(), None, None)
                .map_err(|reason| format!("{reason:?}"))?
                .ok_or("transitive release")?;
            assert_eq!(revision.release_version(), Some("1.0.0"));
            let wrong = ToolContext::parse("worktree=.&package=pkg:cargo/demo@2.0.0")?;
            assert!(!package_is_locked(&selected, &wrong)?);
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .await?;
        assert!(request_plan::publication_for(&first.root).is_none());
        assert!(Arc::ptr_eq(
            &first.published.read().await.current,
            &replacement
        ));
        Ok(())
    }

    /// A question right after an edit of `[search] default_scope` follows the edited file, not
    /// the publication from before it.
    #[tokio::test]
    async fn a_package_question_follows_an_edited_default_scope() -> TestResult {
        let directory = tempfile::tempdir()?;
        let server = request_plan_fixture(directory.path(), "1.0.0").await?;
        for (scope, reads_project) in [("global", false), ("local", true), ("global", false)] {
            crate::server::hermetic_workspace(
                directory.path(),
                &format!("[search]\ndefault_scope = '{scope}'\n"),
            )?;
            let query = rift_search::sparql::GraphQuery::parse(
                "SELECT ?id { SERVICE :search { ?hit :query 'beacon'; :target 'symbol'; :symbol ?id } }",
                &rift_search::sparql::GraphLimits::default(),
            )?;
            assert_eq!(
                server.package_query_reads_project(query).await?,
                reads_project,
                "{scope}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn package_selection_reads_each_checkouts_locked_release() -> TestResult {
        let directory = tempfile::tempdir()?;
        let context = ToolContext::parse("worktree=.&package=pkg:cargo/demo@2.0.0")?;
        for (checkout, version, expected) in [("main", "1.0.0", false), ("other", "2.0.0", true)] {
            let server = request_plan_fixture(&directory.path().join(checkout), version).await?;
            let deadline = server.request_deadline().await;
            let plan = server
                .package_request_plan(&context, false, deadline)
                .await?;
            assert_eq!(package_is_locked(&plan.publication, &context)?, expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_package_plan_propagates_a_refused_configuration() -> TestResult {
        let directory = tempfile::tempdir()?;
        let server = request_plan_fixture(directory.path(), "1.0.0").await?;
        std::fs::write(directory.path().join("rift.toml"), "not valid TOML = [")?;
        server
            .validation
            .observe_paths([rift_core::ProjectPath::new("rift.toml")?])?;
        let deadline = server.request_deadline().await;
        let expected = ConfigurationState::accept(directory.path())
            .accepted_for_tool(wire::ErrorPhase::Read)
            .expect_err("refused configuration");
        // The only checkout keeps its own error, also when the question names no worktree.
        for (context, lacks_worktree) in [
            ("worktree=.&package=pkg:cargo/demo@1.0.0", false),
            ("package=pkg:cargo/demo@1.0.0", true),
        ] {
            let context = ToolContext::parse(context)?;
            let Err(error) = server
                .package_request_plan(&context, lacks_worktree, deadline)
                .await
            else {
                return Err("a refused configuration cannot select a package".into());
            };
            assert_eq!(error.to_string(), expected.to_string());
        }
        Ok(())
    }
    #[tokio::test]
    async fn main_package_selection_stops_before_an_unreadable_later_checkout() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("main");
        let server = request_plan_fixture(&root, "1.0.0").await?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "package");
        let linked = directory.path().join("linked");
        rift_history::fixture::git(
            &root,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("worktree")?,
            ],
        );
        let git_file = std::fs::read_to_string(linked.join(".git"))?;
        let administrative = PathBuf::from(
            git_file
                .trim()
                .strip_prefix("gitdir: ")
                .ok_or("git directory")?,
        );
        std::fs::write(administrative.join("HEAD"), "not a revision\n")?;
        let context = ToolContext::parse("package=pkg:cargo/demo@1.0.0")?;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()?;
        let plan = server
            .package_request_plan(&context, true, server.request_deadline().await)
            .await?;
        assert_eq!(
            plan.answer.worktree,
            rift_history::fixture::printed_folder(&root)
        );
        assert!(package_is_locked(&plan.publication, &context)?);
        drop(recorder);
        assert!(
            !drain
                .queued_records()
                .iter()
                .any(|record| record.message() == "a package context could not be read")
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_implicit_package_selection_skips_an_unreadable_main_checkout() -> TestResult {
        let directory = tempfile::tempdir()?;
        let main = directory.path().join("main");
        let initial = request_plan_fixture(&main, "1.0.0").await?;
        rift_history::fixture::init(&main);
        rift_history::fixture::commit_all(&main, "package");
        let linked = directory.path().join("linked");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("worktree")?,
            ],
        );
        let server = request_plan_fixture(&linked, "2.0.0").await?;
        std::fs::write(main.join(".git/HEAD"), "not a revision\n")?;
        let context = ToolContext::parse("package=pkg:cargo/demo@2.0.0")?;
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()?;
        let plan = server
            .package_request_plan(&context, true, server.request_deadline().await)
            .await?;
        assert_eq!(
            plan.answer.worktree,
            rift_history::fixture::printed_folder(&linked)
        );
        let query = rift_search::sparql::GraphQuery::parse(
            "SELECT ?id { SERVICE :search { ?a :query 'beacon'; :scope 'global'; :context 'package=pkg:cargo/demo@2.0.0'; :symbol ?id } }",
            &rift_search::sparql::GraphLimits::default(),
        )?;
        let selection = query.retrieval_requests()[0].clone();
        let chosen = plan.context.clone();
        SERVICE_PLANS
            .scope(
                vec![ServiceRequestPlan {
                    selection,
                    service: 1,
                    plan: Arc::new(plan),
                }],
                async {
                    let selected = select_service_contexts(query);
                    let selected = &selected.retrieval_requests()[0];
                    assert_eq!(selected.context.as_ref(), Some(&chosen));
                    assert!(!selected.context_lacks_worktree);
                },
            )
            .await;
        drop(recorder);
        assert!(
            drain
                .queued_records()
                .iter()
                .any(|record| record.message() == "a package context could not be read")
        );
        let explicit = ToolContext::parse("worktree=.&package=pkg:cargo/demo@2.0.0")?;
        assert!(
            server
                .package_request_plan(&explicit, false, server.request_deadline().await)
                .await
                .is_err()
        );
        drop(initial);
        Ok(())
    }

    /// A question right after an edit of the manifest waits for the packages of main, also
    /// when it names no worktree.
    #[tokio::test]
    async fn package_selection_waits_for_the_packages_of_main() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("main");
        let server = request_plan_fixture(&root, "1.0.0").await?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "package");
        let linked = directory.path().join("linked");
        rift_history::fixture::git(
            &root,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("worktree")?,
            ],
        );
        let known = Arc::clone(&server.published.read().await.current);
        let packages = Arc::clone(known.reads.dependency_context());
        let reads = known.reads.with_dependency_context(packages);
        let mut pending = known.at_reads(Arc::new(reads.awaiting_dependency_context()));
        pending.source_policy.clone_from(&known.source_policy);
        server.published.write().await.current = Arc::new(pending);
        let context = ToolContext::parse("package=pkg:cargo/demo@1.0.0")?;
        let deadline = server.request_deadline().await;
        let (plan, ()) = tokio::join!(
            server.package_request_plan(&context, true, deadline),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                server.published.write().await.current = Arc::clone(&known);
                server.validation.changed.notify_waiters();
            }
        );
        assert!(package_is_locked(&plan?.publication, &context)?);
        Ok(())
    }

    #[tokio::test]
    async fn package_selection_names_checkouts_it_did_not_load() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("main");
        let server = request_plan_fixture(&root, "1.0.0").await?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "package");
        let linked = directory.path().join("linked");
        rift_history::fixture::git(
            &root,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("worktree")?,
            ],
        );
        let context = ToolContext::parse("package=pkg:cargo/demo@3.0.0")?;
        let Err(error) = server
            .package_request_plan(&context, true, server.request_deadline().await)
            .await
        else {
            return Err("unloaded checkout cannot answer".into());
        };
        assert!(error.to_string().contains("not loaded: linked"), "{error}");
        Ok(())
    }
}

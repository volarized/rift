//! Every integration test of this crate, as one executable: one link, and each shared
//! helper module compiled once. A test file is a module here; a file missing from this list
//! is not compiled.

mod additional_languages;
mod angular_grammar;
mod angular_restore;
mod angular_shadow_scope;
mod grammar_compatibility;
mod jvm;
mod markdown_corpus;
mod native_declarators;
mod restore;
mod rust_static;
mod signature_and_documentation;
mod static_facts_restore;
mod tailwind;
mod web_components;
mod wide_syntax_element_extraction;

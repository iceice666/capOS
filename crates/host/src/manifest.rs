//! Reading what a compiled component can ask the host for.
//!
//! A component can call only the functions it imports, so its import list is
//! an upper bound on its effects. For a program compiled on its own (a
//! harness, a tool) the list is exact down to the function: a component that
//! does not import `workspace.write` cannot write.

use std::collections::BTreeSet;

use wasmtime::Engine;
use wasmtime::component::Component;
use wasmtime::component::types::ComponentItem;

/// Every function a component imports, as `interface#function`.
///
/// Resource types and their destructors are left out: holding or dropping a
/// handle is not an effect.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Manifest(pub BTreeSet<String>);

impl Manifest {
    pub fn of(engine: &Engine, component: &Component) -> Self {
        let mut functions = BTreeSet::new();
        for (import, item) in component.component_type().imports(engine) {
            match item.ty {
                ComponentItem::ComponentFunc(_) => {
                    functions.insert(import.to_string());
                }
                ComponentItem::ComponentInstance(instance) => {
                    let mut any = false;
                    for (name, item) in instance.exports(engine) {
                        if matches!(item.ty, ComponentItem::ComponentFunc(_)) {
                            functions.insert(format!("{import}#{}", display_name(name)));
                            any = true;
                        }
                    }
                    if !any && !is_capability_interface(import) {
                        functions.insert(import.to_string());
                    }
                }
                // Anything else the host does not provide. List it so that it
                // shows up as authority the component asks for.
                _ => {
                    functions.insert(import.to_string());
                }
            }
        }
        Manifest(functions)
    }

    /// Functions this component imports that `parent` does not.
    ///
    /// Empty means this component cannot ask for anything `parent` could not.
    pub fn exceeds(&self, parent: &Manifest) -> Vec<String> {
        self.0.difference(&parent.0).cloned().collect()
    }
}

fn is_capability_interface(import: &str) -> bool {
    import.starts_with("capos:sandbox/caps")
}

/// Turns `[method]workspace.read` into `workspace.read`.
fn display_name(name: &str) -> &str {
    match name.split_once(']') {
        Some((_, rest)) if name.starts_with('[') => rest,
        _ => name,
    }
}

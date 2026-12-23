use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn wrap_main_block(node: &mut Value) -> bool {
    let Some(obj) = node.as_object_mut() else {
        return false;
    };
    let Some(children) = obj.get_mut("children").and_then(Value::as_array_mut) else {
        return false;
    };

    if let Some(idx) = children
        .iter()
        .position(|child| child.get("id").and_then(Value::as_str) == Some("main"))
    {
        let original_main = children[idx].clone();
        children[idx] = json!({
            "id": "main-coach-col",
            "type": "column",
            "divider": {
                "width": 1,
                "color": "border",
                "hover": "accent",
                "active": "accent"
            },
            "children": [
                original_main,
                {
                    "id": "coach-composer",
                    "type": "block",
                    "size": { "px": 216 },
                    "min": 34,
                    "max": 420,
                    "background": "surface",
                    "content": { "mod": "coach-composer" }
                }
            ]
        });
        return true;
    }

    for child in children.iter_mut() {
        if wrap_main_block(child) {
            return true;
        }
    }

    false
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Clones Herdr's `main.json` into `main-coach.json`, wrapping `id: "main"` inside
/// `main-coach-col` with the docked `coach-composer` block (`216px`, `min: 34`, `max: 420`).
/// Returns `(pretty_json, sha256_hex)`.
pub fn clone_main_to_main_coach(main_json: &str) -> Result<(String, String)> {
    let mut layout: Value =
        serde_json::from_str(main_json).context("parse Herdr layouts/main.json")?;

    if !wrap_main_block(&mut layout) {
        return Err(anyhow!(
            "Could not find block with id \"main\" inside layouts/main.json"
        ));
    }

    if let Some(obj) = layout.as_object_mut() {
        obj.insert("title".to_string(), Value::String("Herdr + Coach".to_string()));
    }

    let mut rendered = serde_json::to_string_pretty(&layout)?;
    rendered.push('\n');
    let hash = sha256_hex(rendered.as_bytes());
    Ok((rendered, hash))
}

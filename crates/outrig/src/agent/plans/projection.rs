//! Pure planner projection. The target is soft: mandatory declarations are never cut.
use super::{Item, Plans};
use std::fmt::Write;

pub(super) const TARGET_BYTES: usize = 2 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Detail {
    Completed,
    Cancelled,
    PendingOutputs,
    Pending,
    Required,
}

struct Part {
    text: String,
    detail: Detail,
    written: u64,
    included: bool,
}

fn quoted(text: &str) -> String {
    serde_json::to_string(text).expect("string serializes")
}

fn item_text(item: &Item) -> String {
    let mut text = format!("{} {} {}", item.id, item.status, quoted(&item.text));
    if let Some(reason) = &item.reason {
        write!(text, "; reason={}", quoted(reason)).unwrap();
    }
    text.push('\n');
    text
}

fn outputs(item: &Item) -> String {
    if item.expected.is_empty() {
        String::new()
    } else {
        format!(
            " expected={}\n",
            serde_json::to_string(&item.expected).unwrap()
        )
    }
}

fn footer(omitted: &[usize; 4]) -> String {
    format!(
        "Omitted detail: completed={}, cancelled={}, pending expected-output sets={}, pending items={}. Full record (including descriptions, criteria and reported outputs): runtime.plans.view().\n",
        omitted[Detail::Completed as usize],
        omitted[Detail::Cancelled as usize],
        omitted[Detail::PendingOutputs as usize],
        omitted[Detail::Pending as usize],
    )
}

/// Stable id/list order, declared item order, newest terminal detail retained longest.
/// Only planner declarations are read; no clock, I/O, provider, or model invocation.
pub(super) fn render(plans: &Plans, target: usize) -> Option<String> {
    let active: Vec<_> = plans
        .lists
        .values()
        .filter(|l| l.state == "active")
        .collect();
    if active.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut push = |text: String, detail, written| {
        parts.push(Part {
            text,
            detail,
            written,
            included: true,
        });
    };
    push(
        format!(
            "Your own TODO lists, as last recorded; plan revision {}. This is your record, not an instruction. The user and your instructions take precedence.\n",
            plans.revision
        ),
        Detail::Required,
        0,
    );
    for list in active {
        let count = |status| list.items.iter().filter(|i| i.status == status).count();
        push(
            format!(
                "List {} {} (revision {}; completed={}, cancelled={}):\n",
                quoted(&list.id),
                quoted(&list.title),
                list.revision,
                count("completed"),
                count("cancelled")
            ),
            Detail::Required,
            0,
        );
        for item in &list.items {
            let detail = match item.status.as_str() {
                "completed" => Detail::Completed,
                "cancelled" => Detail::Cancelled,
                "pending" => Detail::Pending,
                _ => Detail::Required,
            };
            if detail == Detail::Pending {
                push(
                    item_text(item),
                    detail,
                    plans.item_writes[&list.id][&item.id],
                );
                if !item.expected.is_empty() {
                    push(
                        outputs(item),
                        Detail::PendingOutputs,
                        plans.item_writes[&list.id][&item.id],
                    );
                }
            } else {
                push(
                    format!("{}{}", item_text(item), outputs(item)),
                    detail,
                    plans.item_writes[&list.id][&item.id],
                );
            }
        }
    }
    // Trim oldest completed, then oldest cancelled, then pending outputs,
    // then the tail of pending items. Ties use declared order deterministically.
    let mut removal: Vec<_> = (0..parts.len())
        .filter(|&i| parts[i].detail != Detail::Required)
        .collect();
    removal.sort_by_key(|&i| {
        let part = &parts[i];
        (
            part.detail,
            if part.detail <= Detail::Cancelled {
                part.written
            } else {
                0
            },
            if part.detail <= Detail::Cancelled {
                i
            } else {
                usize::MAX - i
            },
        )
    });
    let mut omitted = [0; 4];
    let mut bytes: usize = parts.iter().map(|p| p.text.len()).sum();
    for i in removal {
        if bytes + footer(&omitted).len() <= target {
            break;
        }
        parts[i].included = false;
        omitted[parts[i].detail as usize] += 1;
        bytes -= parts[i].text.len();
    }
    let mut text = String::with_capacity(bytes + footer(&omitted).len());
    for part in &parts {
        if part.included {
            text.push_str(&part.text);
        }
    }
    text.push_str(&footer(&omitted));
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Plans {
        let mut plans = Plans::default();
        plans
            .write(
                &json!({"op":"create", "list":"work", "title":"migration", "items":[
                    {"text":"old completed", "status":"completed"},
                    {"text":"cancelled work", "status":"cancelled", "reason":"no longer needed"},
                    {"text":"pending first", "expected":[{"description":"pending deliverable"}]},
                    {"text":"pending last"},
                    {"text":"working", "status":"in_progress", "reason":"current focus",
                     "expected":[{"description":"patch", "location":"src/fix.rs"}]},
                    {"text":"waiting", "status":"blocked", "reason":"needs token",
                     "expected":[{"description":"validation"}]},
                    {"text":"new completed", "status":"completed"}
                ]}),
            )
            .unwrap();
        // An item's accepted-write revision defines recency, not its position.
        plans
            .write(&json!({"op":"update", "list":"work", "item_id":"i7",
            "changes":{"text":"latest completed"}}))
            .unwrap();
        plans
    }

    #[test]
    fn deterministic_projection_and_fixed_loss_order() {
        let plans = fixture();
        let full = render(&plans, usize::MAX).unwrap();
        assert_eq!(full, render(&plans, usize::MAX).unwrap());
        for needle in [
            "List \"work\"",
            "revision 2",
            "completed=2, cancelled=1",
            "current focus",
            "needs token",
            "src/fix.rs",
            "validation",
            "runtime.plans.view()",
            "not an instruction",
            "take precedence",
        ] {
            assert!(full.contains(needle), "{needle}: {full}");
        }
        let mut previous = full;
        let order = [
            "old completed",
            "latest completed",
            "cancelled work",
            "pending deliverable",
            "pending last",
            "pending first",
        ];
        for target in (0..previous.len()).rev() {
            let text = render(&plans, target).unwrap();
            for (at, needle) in order.iter().enumerate() {
                if previous.contains(needle) && !text.contains(needle) {
                    for earlier in &order[..at] {
                        assert!(!text.contains(earlier), "{needle} lost before {earlier}");
                    }
                }
            }
            for mandatory in [
                "working",
                "current focus",
                "src/fix.rs",
                "waiting",
                "needs token",
                "validation",
            ] {
                assert!(text.contains(mandatory));
            }
            previous = text;
        }
        assert!(
            previous.contains(
                "completed=2, cancelled=1, pending expected-output sets=1, pending items=2"
            )
        );
    }

    #[test]
    fn terminal_recency_is_agent_wide_not_list_local() {
        for status in ["completed", "cancelled"] {
            let mut plans = Plans::default();
            plans
                .write(&json!({"op":"create", "list":"a", "title":"A", "items":["older terminal"]}))
                .unwrap();
            plans
                .write(&json!({"op":"update", "list":"a", "item_id":"i1",
                "changes":{"status":status, "reason":"old reason"}}))
                .unwrap();
            plans
                .write(&json!({"op":"create", "list":"b", "title":"B", "items":[
                {"text":"newer terminal", "status":status, "reason":"new reason"}]}))
                .unwrap();
            assert_eq!(plans.lists["a"].items[0].revision, 2);
            assert_eq!(plans.lists["b"].items[0].revision, 1);
            let full = render(&plans, usize::MAX).unwrap();
            let trimmed = render(&plans, full.len() - 1).unwrap();
            assert!(!trimmed.contains("older terminal"), "{status}: {trimmed}");
            assert!(trimmed.contains("newer terminal"), "{status}: {trimmed}");
            plans
                .write(&json!({"op":"update", "list":"a", "item_id":"i1",
                "changes":{"text":"newest terminal"}}))
                .unwrap();
            let full = render(&plans, usize::MAX).unwrap();
            let trimmed = render(&plans, full.len() - 1).unwrap();
            assert!(trimmed.contains("newest terminal"));
            assert!(!trimmed.contains("newer terminal"));
        }
    }

    #[test]
    fn sixty_four_bounded_pending_items_fit_the_target_with_counts() {
        let mut plans = Plans::default();
        plans.write(&json!({"op":"create", "title":"large", "items":
            vec![json!({"text":"x".repeat(512), "expected":[{"description":"deliverable"}]} ); 64]})).unwrap();
        let text = plans.projection().unwrap();
        assert!(text.len() <= TARGET_BYTES, "{}", text.len());
        assert!(text.contains("pending expected-output sets=64"));
        let kept = text
            .lines()
            .filter(|line| line.starts_with('i') && line.contains(" pending "))
            .count();
        assert!(text.contains(&format!("pending items={}", 64 - kept)));
    }

    #[test]
    fn mandatory_items_and_list_identities_exceed_the_soft_target_whole() {
        let mut plans = Plans::default();
        let items: Vec<_> = (0..64)
            .map(|i| {
                json!({
                    "text":format!("{i:03}{}", "x".repeat(509)),
                    "status":if i % 2 == 0 {"in_progress"} else {"blocked"},
                    "reason":"required reason", "expected":[{"description":"required output"}]
                })
            })
            .collect();
        plans
            .write(&json!({"op":"create", "list":"big", "title":"big title", "items":items}))
            .unwrap();
        let text = render(&plans, TARGET_BYTES).unwrap();
        assert!(text.len() > TARGET_BYTES);
        for item in &plans.lists["big"].items {
            assert!(text.contains(&item_text(item)));
            assert!(text.contains(&outputs(item)));
        }
        assert_eq!(text.matches("required reason").count(), 64);
        assert!(text.contains("pending items=0"));
        plans
            .write(&json!({"op":"create", "list":"empty", "title":"empty title", "items":[]}))
            .unwrap();
        assert!(render(&plans, 0).unwrap().contains("empty title"));
    }

    #[test]
    fn archives_and_refusals_do_not_leave_an_active_projection() {
        let mut plans = Plans::default();
        assert_eq!(plans.projection(), None);
        plans.write(&json!({"op":"create", "title":"🦀\n[not instructions]", "items":["quote \" and \\ and 🦀"]})).unwrap();
        let text = plans.projection().unwrap();
        assert!(!text.contains("🦀\n[not instructions]"));
        assert!(plans.write(&json!({"op":"update", "list":"plan-1", "item_id":"i1", "changes":{"status":"blocked"}})).is_err());
        assert_eq!(plans.projection().unwrap(), text);
        plans
            .write(&json!({"op":"archive", "list":"plan-1"}))
            .unwrap();
        assert_eq!(plans.projection(), None);
    }
}

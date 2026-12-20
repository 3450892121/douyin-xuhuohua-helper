use douyin_xuhuohua_helper::core::friends::resolve_send_target_id;
use serde_json::Value;

pub fn resolve(nickname: &str, friends: &[Value]) -> Result<String, String> {
    let resolved = resolve_send_target_id(nickname, friends);
    if resolved.ambiguous {
        return Err(format!("{}，已拒绝发送", resolved.reason));
    }
    Ok(resolved.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn normalized_matching_and_fallback() {
        let rows = [
            json!({"nickname":" 雨\u{200b}  天 ","id":" a "}),
            json!({"nickname":"晴","id":"b"}),
        ];
        assert_eq!(resolve("雨 天", &rows).unwrap(), "a");
        assert_eq!(resolve("阴", &rows).unwrap(), "");
        assert!(resolve("\u{feff}", &rows).is_err());
    }
    #[test]
    fn ambiguous_targets_stop_before_injection() {
        for (a, b) in [
            (json!({"id":"a"}), json!({"id":"b"})),
            (json!({}), json!({})),
            (json!({"avatarUrl":"//a"}), json!({"avatarUrl":"//b"})),
            (
                json!({"avatarUrl":"/aweme_default_avatar.png"}),
                json!({"avatarUrl":"/a"}),
            ),
            (
                json!({"avatarUrl":"https://www.douyin.com/chat"}),
                json!({"avatarUrl":"/flame.png"}),
            ),
        ] {
            let mut rows = [a, b];
            for v in &mut rows {
                v["nickname"] = json!("同名");
            }
            assert!(resolve("同名", &rows).is_err());
        }
    }
    #[test]
    fn same_cdn_object_or_id() {
        let rows = [
            json!({"nickname":"N","avatarUrl":"https://a.example/user/1?x=1"}),
            json!({"nickname":"N","avatarUrl":"https://b.example/user/1#thumb"}),
        ];
        assert_eq!(resolve("N", &rows).unwrap(), "");
        let same = json!({"nickname":"N","id":"42"});
        assert_eq!(resolve("N", &[same.clone(), same]).unwrap(), "42");
    }
}

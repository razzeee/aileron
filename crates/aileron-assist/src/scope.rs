pub const START_FAILED: &str = "be02cf6855d2428ba40df7e9d022f03d";
pub const UNIT_FAILED: &str = "d9b373ed55a64feb8242e02dbe79a49c";

pub fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

pub fn valid_service(name: &str) -> bool {
    name.len() <= 255
        && name.ends_with(".service")
        && name.len() > ".service".len()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.:@-".contains(&c))
}

pub fn failure_filters() -> [String; 8] {
    [
        "PRIORITY=0".into(),
        "PRIORITY=1".into(),
        "PRIORITY=2".into(),
        "PRIORITY=3".into(),
        "+".into(),
        "_PID=1".into(),
        format!("MESSAGE_ID={START_FAILED}"),
        format!("MESSAGE_ID={UNIT_FAILED}"),
    ]
}

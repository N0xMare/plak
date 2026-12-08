use super::NodeLineId;

const LINE: &str = "0190c3a1-5b7e-7c2d-9f00-0123456789ab";

#[test]
fn a_line_id_is_canonical_non_nil_uuid_text() {
    assert_eq!(NodeLineId::parse(LINE).unwrap().as_str(), LINE);
    for refused in [
        "",
        "0190C3A1-5B7E-7C2D-9F00-0123456789AB",
        "00000000-0000-0000-0000-000000000000",
        "0190c3a15b7e7c2d9f000123456789ab",
        "0190c3a1-5b7e-7c2d-9f00-0123456789ag",
        "0190c3a1_5b7e-7c2d-9f00-0123456789ab",
    ] {
        assert!(NodeLineId::parse(refused).is_err(), "{refused}");
    }
    let encoded = serde_json::to_string(&NodeLineId::parse(LINE).unwrap()).unwrap();
    assert_eq!(encoded, format!("\"{LINE}\""));
    assert!(serde_json::from_str::<NodeLineId>("\"not-a-line\"").is_err());
}

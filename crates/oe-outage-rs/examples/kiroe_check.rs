//! Read-only check of Kirovohradoblenergo's undated actual-gpv-graphs response.
//! Input is the public JSON envelope on stdin. Never assign it to a day or
//! infer cancellation from an empty response or an all-clear grid.
use serde_json::{Value, json};
use std::io::{self, Read};

const MAX_BYTES: u64 = 128 * 1024;

fn parse(body: &Value) -> Result<Value, &'static str> {
    if body["success"] != true {
        return Err("operator did not confirm the response");
    }
    let data = body["data"].as_object().ok_or("missing data")?;
    if data.len() != 12 {
        return Err("expected twelve queues");
    }
    let mut groups = serde_json::Map::new();
    let mut has_restrictions = false;
    for number in 1..=6 {
        for part in 1..=2 {
            let id = format!("{number}.{part}");
            let times = data
                .get(&id)
                .and_then(|q| q["times"].as_object())
                .filter(|t| t.len() == 48)
                .ok_or("missing queue or incomplete time grid")?;
            let mut slots = Vec::with_capacity(48);
            for i in 0..48 {
                let key = format!("{:02}:{:02}", i / 2, i % 2 * 30);
                let state = match times.get(&key).and_then(Value::as_str) {
                    Some("0") => "yes",
                    Some("1") => "planned_off",
                    Some("10") => "maybe",
                    _ => return Err("missing half-hour or unsupported status"),
                };
                has_restrictions |= state != "yes";
                slots.push(state);
            }
            groups.insert(format!("GPV{id}"), json!(slots));
        }
    }
    Ok(json!({
        "status": if has_restrictions {"undated"} else {"unconfirmed_clear"},
        "date": null, "slot_minutes": 30, "groups": groups,
        "eligible_for_notifications": false
    }))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    io::stdin().take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("oversized operator response".into());
    }
    let input: Value = serde_json::from_slice(&bytes)?;
    match parse(&input) {
        Ok(output) => println!("{output}"),
        Err(reason) => {
            println!(
                "{}",
                json!({"status":"no_data","eligible_for_notifications":false})
            );
            return Err(reason.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> Value {
        let mut data = json!({});
        for h in 0..24 {
            for minute in ["00", "30"] {
                for n in 1..=6 {
                    for p in 1..=2 {
                        data[format!("{n}.{p}")]["times"][format!("{h:02}:{minute}")] = json!("0");
                    }
                }
            }
        }
        json!({"success":true, "data":data})
    }

    #[test]
    fn missing_and_clear_are_never_cancellation() {
        assert!(parse(&json!({"success":true,"data":{}})).is_err());
        let mut response = grid();
        let clear = parse(&response).unwrap();
        assert_eq!(clear["status"], "unconfirmed_clear");
        assert_eq!(clear["eligible_for_notifications"], false);
        response["success"] = json!(false);
        assert!(parse(&response).is_err());
    }

    #[test]
    fn preserve_possible_and_exact_half_hours() {
        let mut response = grid();
        response["data"]["1.1"]["times"]["04:30"] = json!("10");
        response["data"]["6.2"]["times"]["23:30"] = json!("1");
        let result = parse(&response).unwrap();
        assert_eq!(result["status"], "undated");
        assert_eq!(result["groups"]["GPV1.1"][8], "yes");
        assert_eq!(result["groups"]["GPV1.1"][9], "maybe");
        assert_eq!(result["groups"]["GPV6.2"][47], "planned_off");
        assert_eq!(result["eligible_for_notifications"], false);
    }

    #[test]
    fn fail_closed_on_changed_schema() {
        let mut response = grid();
        response["data"]["2.2"]["times"]["00:00"] = json!("new");
        assert!(parse(&response).is_err());
        let times = response["data"]["2.2"]["times"].as_object_mut().unwrap();
        times.remove("00:00");
        times.insert("24:00".to_string(), json!("0"));
        assert!(parse(&response).is_err());
        let mut response = grid();
        response["data"].as_object_mut().unwrap().remove("6.2");
        assert!(parse(&response).is_err());
    }
}

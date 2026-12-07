//! What Python does with the arguments below, checked by hand against CPython 3.13
//! (`list(x)`, `len(x)`, `x[i]`, `x.id`).

use py_args::{PyArg, attr, type_name};
use serde_json::json;

#[test]
fn iteration_len_and_index() {
    let tuple = json!({"$tuple": ["a", 1]});
    assert_eq!(PyArg::of(&tuple).items(), Ok(vec![json!("a"), json!(1)]));
    assert_eq!(PyArg::of(&tuple).index(-1), Ok(json!(1)));
    assert_eq!(
        PyArg::of(&tuple).index(2),
        Err("IndexError: tuple index out of range".into())
    );
    let text = json!("\u{447}e");
    assert_eq!(PyArg::of(&text).py_len(), Ok(2));
    assert_eq!(
        PyArg::of(&text).items(),
        Ok(vec![json!("\u{447}"), json!("e")])
    );
    let dict = json!({"b": 1, "a": 2});
    assert_eq!(PyArg::of(&dict).items(), Ok(vec![json!("b"), json!("a")]));
    assert_eq!(PyArg::of(&dict).index(0), Err("KeyError: 0".into()));
    let pairs = json!({"$dict": [[false, "zero"], [1, "one"]]});
    assert_eq!(PyArg::of(&pairs).index(0), Ok(json!("zero")));
    assert_eq!(PyArg::of(&pairs).index(1), Ok(json!("one")));
    assert_eq!(PyArg::of(&pairs).items(), Ok(vec![json!(false), json!(1)]));
    let bytes = json!({"$bytes": [7]});
    assert_eq!(PyArg::of(&bytes).index(0), Ok(json!(7)));
    assert_eq!(
        PyArg::of(&bytes).index(1),
        Err("IndexError: index out of range".into())
    );
    let set = json!({"$set": ["x"]});
    assert_eq!(
        PyArg::of(&set).index(0),
        Err("TypeError: 'set' object is not subscriptable".into())
    );
    assert_eq!(
        PyArg::of(&json!(5)).items(),
        Err("TypeError: 'int' object is not iterable".into())
    );
    assert_eq!(
        PyArg::of(&json!(null)).py_len(),
        Err("TypeError: object of type 'NoneType' has no len()".into())
    );
    assert_eq!(type_name(&json!({"$float": "1.0"})), "float");
    assert_eq!(
        type_name(&json!({"$int": "123456789012345678901234567890"})),
        "int"
    );
    assert_eq!(type_name(&json!(1.5)), "float");
}

#[test]
fn dataclass_attributes() {
    let source = json!({"$object": "Source", "attrs": {"id": "dtek-kyiv", "url": "https://x"}});
    assert_eq!(attr(&source, "Source", "url"), Ok(&json!("https://x")));
    assert_eq!(
        attr(&source, "Source", "name"),
        Err("AttributeError: 'Source' object has no attribute 'name'".into())
    );
    assert_eq!(
        attr(&source, "Other", "id"),
        Err("AttributeError: 'dict' object has no attribute 'id'".into())
    );
    assert_eq!(
        attr(&json!({"id": "x"}), "Source", "id"),
        Err("AttributeError: 'dict' object has no attribute 'id'".into())
    );
    assert_eq!(
        attr(&json!(["a"]), "Source", "id"),
        Err("AttributeError: 'list' object has no attribute 'id'".into())
    );
}

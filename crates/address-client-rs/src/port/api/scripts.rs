//! The page scripts of `app/address_client.py`, byte for byte (the harness export `constants`
//! compares them with the original's).

/// `_CONTEXT_FUNCTION`: the page context, with the street catalogue when its argument is true.
macro_rules! context_function {
    () => {
        r#"(withStreets) => {
    const s = DisconSchedule;
    const m = s.messages;
    const streets = s.streets;
    const flags = {};
    for (const name of ['showCurOutage', 'showCurSchedule', 'showTableSchedule',
                        'showTablePlan', 'showTableFact', 'showUserGroup']) {
        if (s[name] !== undefined) flags[name] = s[name];
    }
    const context = {
        street_catalog: Array.isArray(streets) ? 'list'
            : (streets && typeof streets === 'object' ? 'dict' : null),
        preset: s.preset || {},
        fact: s.fact || {},
        messages: m instanceof Map ? Object.fromEntries(m) : (m || {}),
        flags,
        current_week_day_index: s.currentWeekDayIndex ?? null,
        source_update: s.updateTimestamp ?? s.fact?.update ?? null,
        update: s.fact?.update ?? null,
        cekText: s.cekText ?? null,
    };
    if (withStreets) context.streets = streets;
    return context;
}"#
    };
}

/// `ADDRESS_READY_JS`: the page has `DisconSchedule` with `preset` and `ajax`, and jQuery.
pub const ADDRESS_READY_JS: &str = r#"() => typeof DisconSchedule !== 'undefined'
    && !!DisconSchedule.preset && !!DisconSchedule.ajax
    && typeof jQuery !== 'undefined' && typeof jQuery.ajax === 'function'"#;

/// `CONTEXT_JS`: the full page context, street catalogue included.
pub const CONTEXT_JS: &str = concat!("() => (", context_function!(), ")(true)");

/// `LOOKUP_STATE_JS`: the catalogue's shape and the schedule's update time only.
pub const LOOKUP_STATE_JS: &str = r#"() => {
    const streets = DisconSchedule.streets;
    return {
        street_catalog: Array.isArray(streets) ? 'list'
            : (streets && typeof streets === 'object' ? 'dict' : null),
        update: DisconSchedule.fact?.update ?? '',
    };
}"#;

/// `LOOKUP_JS`: `getHomeNum` through the page's own jQuery, called with `{data, timeout}`.
pub const LOOKUP_JS: &str = concat!(
    r#"({data, timeout}) => new Promise((resolve) => {
    const readContext = "#,
    context_function!(),
    r#";
    const s = DisconSchedule;
    jQuery.ajax({
        url: s.ajax?.url || '/ua/ajax',
        type: 'POST',
        data: {method: 'getHomeNum', data},
        dataType: 'json',
        timeout,
    }).done((answer) => {
        if (answer && answer.result === true) {
            if (Object.hasOwn(answer, 'showCurOutageParam'))
                s.showCurOutage = answer.showCurOutageParam;
            for (const name of ['showCurSchedule', 'showTableSchedule', 'showTablePlan',
                                'showTableFact', 'showUserGroup']) {
                if (Object.hasOwn(answer, name)) s[name] = answer[name];
            }
            if (Object.hasOwn(answer, 'updateTimestamp'))
                s.updateTimestamp = answer.updateTimestamp;
            if (answer.fact && typeof answer.fact === 'object') s.fact = answer.fact;
            if (answer.preset && typeof answer.preset === 'object') s.preset = answer.preset;
        }
        resolve({raw: answer, context: readContext(false)});
    }).fail((xhr, textStatus) => {
        if (textStatus === 'parsererror' && xhr.status >= 200 && xhr.status < 300) {
            resolve({raw: xhr.responseText, invalid_json: true, context: readContext(false)});
        } else {
            resolve({transport_error: {status: xhr.status || 0, text_status: textStatus}});
        }
    });
})"#
);

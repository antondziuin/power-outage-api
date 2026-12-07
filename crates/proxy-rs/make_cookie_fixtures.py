"""Writes tests/fixtures/cookies.json for proxy-rs: what CPython 3.13's http.cookiejar does
under httpx 0.28 (httpx.Cookies: extract_cookies of a response, set_cookie_header of a request
on a copy of the jar, as the client does) with its clock frozen per step. tests/cookies.rs
replays it against port::api::CookieJar and port::api::http2time.

- "http2time": [text, now, seconds | null | "error"]: http.cookiejar.http2time with
  time.time() at `now` ("error": it raises, which drops every Set-Cookie of the response).
- "jars": scenarios of steps ["set", now, url, [Set-Cookie values]] and
  ["get", now, url, Cookie header | null], on hand-picked and random inputs.

The `now` values sit mid-year, so the local year two-digit years are read against is the same
in every time zone. No app module is imported and nothing touches the network.

Run from the repository root: python rust/proxy-rs/make_cookie_fixtures.py
"""
import http.cookiejar
import json
import random
import sys
import time
import types
import warnings
from pathlib import Path

import httpx

assert sys.version_info[:2] == (3, 13), sys.version
assert httpx.__version__ == "0.28.1", httpx.__version__
HERE = Path(__file__).resolve().parent
TAB, NBSP, ZH = chr(9), chr(0xA0), chr(0x436)

NOW = [1782043200, 1782086399, 3328473600, 2507025600, 2539252800, 1593345600]  # 2026-06-21 ...
NOW_2026 = 1782043200  # 2026-06-21T12:00:00Z

CLOCK = {"now": NOW_2026}
http.cookiejar.time = types.SimpleNamespace(time=lambda: CLOCK["now"], localtime=time.localtime)
warnings.simplefilter("ignore")


def http2time(text, now):
    CLOCK["now"] = now
    try:
        return http.cookiejar.http2time(text)
    except Exception:  # noqa: BLE001
        return "error"


DAYS = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]


def forms(t):
    """Expires texts for the instant t, in the forms servers send."""
    g = time.gmtime(t)
    day, mon, yr = g.tm_mday, MONTHS[g.tm_mon - 1], g.tm_year
    clock = "%02d:%02d:%02d" % (g.tm_hour, g.tm_min, g.tm_sec)
    wd = DAYS[g.tm_wday]
    return [
        "%s, %02d %s %04d %s GMT" % (wd, day, mon, yr, clock),
        "%s, %02d-%s-%04d %s GMT" % (wd, day, mon, yr, clock),
        "%s, %02d-%s-%02d %s GMT" % (wd, day, mon, yr % 100, clock),
        "%s, %02d %s %04d %s UTC" % (wd, day, mon, yr, clock),
        "%02d %s %04d %s" % (day, mon, yr, clock),
        "%02d %s %04d %s +0100" % (day, mon, yr, clock),
        "%02d-%02d-%04d %s -08:00" % (day, g.tm_mon, yr, clock),
        "%s, %02d %s %04d %s EST" % (wd, day, mon.upper(), yr, clock),
        '"%s, %02d %s %04d %s GMT"' % (wd, day, mon, yr, clock),
        "%sday, %d/%s/%d %s Z (GMT)" % (wd, day, mon.lower(), yr, clock[:5]),
    ]


DATES = [
    "Wed, 09 Feb 1994 22:23:32 GMT", "Tuesday, 08-Feb-94 14:15:29 GMT", "Tuesday, 08-Feb-1994 14:15:29 GMT",
    "09 Feb 1994 22:23:32 GMT", "08-Feb-94 14:15:29 GMT", "08-Feb-1994 14:15:29 GMT", "  08-Feb-1994 14:15:29 GMT  ",
    "Wed, 18 Nov 2026 00:00:00 UTC", "Sun, 01-Jan-40 00:00:00 GMT", "Sun, 01-Jan-76 00:00:00 GMT",
    "Sun, 01-Jan-25 00:00:00 GMT", "01-Jan-00", "01 Jan 99 1:02", "01 Jan 999", "1 jan 2030 12:00 AM",
    "1 Jan 2030 12:00 PMT", "1 Jan 2030 12:00 pm", "1 Jan 2030 12:00am", "1 Jan 2030 12:00:00 +0130 (EET)",
    "1 Jan 2030 12:00:00 -1", "1 Jan 2030 12:00:00 +123", "1 Jan 2030 12:00:00 +12345", "1 Jan 2030 1200",
    "1 Jan 2030:12:00", "1 Jan 20301200", "1 Jan 203012", "1-Jan-2030", "1/1/2030", "13/13/2030", "1 Jaz 2030",
    "1 1_2 2030", "1 012 2030", "1 00 2030", "1 _1 2030", "1 Jan 1969", "1 Jan 1970", "31 Feb 2030 24:59:61",
    "32 Jan 2030", "00 Jan 2030", "1 Jan 2030 25:00", "1 Jan 2030 23:60", "1 Jan 9999 23:59:59",
    "1 Jan 10000", "Wed, 09 Jaz 1994 22:23:32 GMT", "Wed, 00 Feb 1994 22:23:32 GMT", "Wed, 09 Feb 1969 22:23:32 GMT",
    "Wed, 31 Feb 2030 24:00:61 GMT", "Wed, 09 Feb 1994 22:23:32 GMT ", "wed, 09 Feb 1994 22:23:32 GMT",
    "Xyz, 09 Feb 1994 22:23:32 GMT", "Mon,09 Feb 1994", "MONDAY 09 Feb 1994", "Mo 09 Feb 1994", "1 Jan " + "0" * 4301,
    "1 Jan " + "2" * 4300, "1 " + "1" * 4301 + " 2030", "1" + TAB + "Jan" + TAB + "2030", "1" + NBSP + "Jan 2030",
    NBSP + "1 Jan 2030", "1 Jan 2030" + NBSP, "1 J" + ZH + "n 2030", "", " ", "garbage", "1 Jan 2030 (GMT) x",
    "1 Jan 2030 GMT (GMT)", "1 Jan 2030 (G_1)", "1 Jan 2030 ()", "1 Jan 2030 Z", "1 Jan 2030 UT", "1 Jan 2030 gmt",
    "1 Jan 2030 +00:30", "1 Jan 2030 12:00 +0100 GMT", "1 - Jan - 2030", "1--Jan--2030", "1 Jan-2030", "1-Jan 2030",
]


def date_cases():
    out = []
    for now in NOW:
        for text in DATES:
            out.append([text, now, http2time(text, now)])
        for delta in (-86400 * 400, -1, 0, 1, 3600, 86400 * 365 * 30):
            for text in forms(now + delta):
                out.append([text, now, http2time(text, now)])
    rnd = random.Random(11)
    parts = ["1", "01", "31", "9", " ", "-", "/", ":", "Jan", "feb", "Foo", "12", "2030", "94", "40", "1999", "GMT",
             "UTC", "EST", "+0100", "-08", "(", ")", "AM", "pm", ",", "Wed", "x", TAB, "00", "61"]
    for _ in range(1500):
        text = "".join(rnd.choice(parts) for _ in range(rnd.randint(2, 10)))
        now = rnd.choice(NOW)
        out.append([text, now, http2time(text, now)])
    return out


URLS = [
    "http://example.com/", "https://example.com/a/b", "http://sub.example.com/a/", "http://example.com:8080/x",
    "http://localhost/p/q", "http://LOCALHOST:80/", "http://1.2.3.4/x/y", "http://[::1]:8080/x", "https://[::1]/",
    "http://user:pw@example.com/q/", "http://us%3Ar@example.com:81/", "https://example.com/a%7eb/c",
    "http://example.com/A%20b/c", "http://example.com/a[1]/b", "http://other.org/", "http://example.com",
    "http://ample.com/", "https://www.example.co.uk/x", "http://example.com/foo", "http://example.com/foobar",
    "http://example.com/foo/bar", "http://a.example.com:443/", "https://example.com:443/z", "http://x.local/",
    "http://dtek.test/dtek/kyiv/ua/shutdowns?c2", "http://example.com/" + ZH + "/x",
]

SETS = [
    "a=1", "a=2", "b", "a= 1 ", "=v", ' a="q" ', "a=1=2", "c=3", "Path=x", "expires=1", ZH + "=" + ZH, "x y=1",
    "n=v" + NBSP, "", " ", ";a=1", "d=4", "e=5",
]
ATTRS = [
    "Path=/", "Path=/a", "Path=/a/", "path=/A b", "Path=", "Path", "PATH=/foo", "Path=/foo/", "Path=/" + ZH,
    "Path=/a%7eb", "Path=x", "Domain=example.com", "Domain=.example.com", "domain=EXAMPLE.com", "Domain=",
    "Domain", "Domain=com", "Domain=.com", "Domain=other.org", "Domain=sub.example.com", "Domain=local",
    "Domain=.local", "Domain=ample.com", "Domain=localhost", "Domain=1.2.3.4", "Domain=.co.uk",
    "Domain=example.co.uk", "Domain=x.local",
    "Max-Age=0", "Max-Age=-1", "Max-Age=60", "max-age=+5", "Max-Age=1_0", "Max-Age=x", "Max-Age=", "Max-Age",
    "Max-Age=99999999999999999999999", "Max-Age=" + "9" * 400, "Max-Age=-" + "9" * 30, "Max-Age=" + chr(0x663),
    "Max-Age= 7 ", "Max-Age=3600",
    "Secure", "secure=", "Secure=0", "SECURE", "Port", "Port=80", 'Port="80,443"', "Port=8080", "Port=x",
    "Port= 80 , 8080", "Port=81", "Port=", "Version=1", "Version=0", "Version=2", "Version=-1", "Version",
    'Version="1"', "Version=x", "Version= 0 ", "HttpOnly", "Comment=x", "Comment", "Discard", "SameSite=Lax",
    "", " ", "=x", "Expires", "Expires=", "Expires=bogus",
]


def expiry_attrs(now):
    out = []
    for delta in (-86400 * 400, -1, 0, 1, 7200, 86400 * 365 * 20):
        out += ["Expires=" + text for text in forms(now + delta)]
    out += ["Expires=" + d for d in DATES[:12]]
    out += ["Expires=Wed, 09 Jaz 1994 22:23:32 GMT", "Expires=1 Jan " + "1" * 4301]
    return out


class Jar:
    """httpx.Cookies driven as httpx.Client drives it."""

    def __init__(self):
        self.cookies = httpx.Cookies()

    def set(self, now, url, values):
        CLOCK["now"] = now
        request = httpx.Request("GET", url)
        fields = [(b"Set-Cookie", v.encode("latin-1")) for v in values]
        self.cookies.extract_cookies(httpx.Response(200, headers=fields, request=request))

    def get(self, now, url):
        CLOCK["now"] = now
        request = httpx.Request("GET", url)
        try:
            httpx.Cookies(self.cookies).set_cookie_header(request)
        except UnicodeEncodeError as exc:
            return {"error": str(exc)}
        return request.headers.get("cookie")


def run(steps):
    jar, out = Jar(), []
    for step in steps:
        if step[0] == "set":
            _, now, url, values = step
            # The fields as bytes, written as latin-1 text (the port's HeaderList): str values
            # are sent as UTF-8, a bytes value as it is.
            values = [v.decode("latin-1") if isinstance(v, bytes) else v.encode("utf-8").decode("latin-1") for v in values]
            jar.set(now, url, values)
            out.append(["set", now, url, values])
        else:
            _, now, url = step
            out.append(["get", now, url, jar.get(now, url)])
    return out


def hand_picked():
    t = 1795161600  # 2026-11-20T08:00:00Z, the provider profile's frozen instant
    review = [
        "a=1; Path=/", "b=1; Path=/", "eq=1; Path=/; Expires=Fri, 20 Nov 2026 08:00:00 GMT",
        "eqplus=1; Path=/; Expires=Fri, 20 Nov 2026 08:00:01 GMT", "utc=1; Path=/; Expires=Wed, 18 Nov 2026 00:00:00 UTC",
        "two=1; Path=/; Expires=Sun, 01-Jan-40 00:00:00 GMT", "age=1; Path=/; Max-Age=3600",
    ]
    u = "http://127.0.0.1:38801/dtek/kyiv/ua/shutdowns"
    scenarios = [
        [["set", t, u + "?c1", review], ["set", t, u + "?c2", ["a=2; Path=/"]], ["get", t, u + "?c2"],
         ["get", t + 3600, u], ["get", t + 1, "http://127.0.0.1:38801/"]],
        # a name deleted and set again moves to the end; one replaced keeps its place
        [["set", NOW_2026, "http://example.com/", ["a=1", "b=1", "c=1"]],
         ["set", NOW_2026, "http://example.com/", ["b=2; Max-Age=0", "a=3"]], ["get", NOW_2026, "http://example.com/"],
         ["set", NOW_2026, "http://example.com/", ["b=4"]], ["get", NOW_2026, "http://example.com/"]],
        # set and delete in one response: the cookies are made first, then set
        [["set", NOW_2026, "http://example.com/", ["a=1"]],
         ["set", NOW_2026, "http://example.com/", ["a=2", "a=3; Max-Age=0"]], ["get", NOW_2026, "http://example.com/"]],
        # domains and paths keep their first places; the header sorts by path length only
        [["set", NOW_2026, "http://sub.example.com/a/b", ["x=1", "y=1; Domain=example.com", "z=1; Path=/"]],
         ["set", NOW_2026, "http://sub.example.com/", ["w=1", "x=2; Path=/a"]],
         ["get", NOW_2026, "http://sub.example.com/a/b"], ["get", NOW_2026, "http://example.com/a/x"]],
        # an exception drops every Set-Cookie of the response, after the deletions before it
        [["set", NOW_2026, "http://example.com/", ["a=1", "b=1"]],
         ["set", NOW_2026, "http://example.com/", ["a=; Max-Age=0", "c=1", "d=1; Max-Age"]],
         ["get", NOW_2026, "http://example.com/"],
         ["set", NOW_2026, "http://example.com/", ["e=1", "f=1; Expires=Wed, 09 Jaz 1994 22:23:32 GMT"]],
         ["get", NOW_2026, "http://example.com/"],
         ["set", NOW_2026, "http://example.com/", ["b=; Max-Age=-5", "g=1; Max-Age=" + "9" * 400, "h=1"]],
         ["get", NOW_2026, "http://example.com/"]],
        # the first value of an attribute counts; an invalid Expires lets a later one count
        [["set", NOW_2026, "http://example.com/a/b", ["a=1; Path=/a; Path=/", "b=1; Expires=bogus; Expires=Wed, 09 Feb 1994 22:23:32 GMT",
                                                       "c=1; Max-Age=60; Expires=Wed, 09 Feb 1994 22:23:32 GMT",
                                                       "d=1; Expires=Wed, 09 Feb 1994 22:23:32 GMT; Max-Age=60"]],
         ["get", NOW_2026, "http://example.com/a/b"], ["get", NOW_2026 + 61, "http://example.com/a/b"]],
        # header bytes: UTF-8 when every field decodes, else latin-1; a non-ASCII Cookie raises
        [["set", NOW_2026, "http://example.com/", ["a=" + ZH + "; Path=/", " b" + NBSP + "=1" + NBSP]],
         ["get", NOW_2026, "http://example.com/x"], ["set", NOW_2026, "http://example.com/", ["a=1"]],
         ["get", NOW_2026, "http://example.com/x"],
         ["set", NOW_2026, "http://example.com/", ["c=" + ZH + "; Path=/x", bytes([100, 61, 0xE9]) + b"; Path=/x/"]],
         ["get", NOW_2026, "http://example.com/x/"],
         ["set", NOW_2026, "http://EXAMPLE.com/", [b"e=1; Domain=EX" + bytes([0xC9]) + b".com",
                                                  "f=1; Domain=" + ZH.upper() + ".example.com"]],
         ["get", NOW_2026, "http://example.com/x/"]],
    ]
    return [run(s) for s in scenarios]


def random_jars():
    rnd = random.Random(23)
    out = []
    for _ in range(700):
        now = rnd.choice(NOW[:3])
        exp = expiry_attrs(now)
        steps, used = [], []

        def url():
            # mostly a URL cookies were set from, so most requests carry some
            return rnd.choice(used) if used and rnd.random() < 0.6 else rnd.choice(URLS)

        for _ in range(rnd.randint(2, 7)):
            if rnd.random() < 0.55:
                values = []
                for _ in range(rnd.randint(1, 4)):
                    attrs = [rnd.choice(ATTRS + exp) for _ in range(rnd.randint(0, 4))]
                    values.append("; ".join([rnd.choice(SETS)] + attrs))
                used.append(rnd.choice(URLS))
                steps.append(["set", now, used[-1], values])
            else:
                steps.append(["get", now, url()])
            if rnd.random() < 0.3:
                now += rnd.choice([1, 59, 3600, 86400 * 40])
        steps.append(["get", now, url()])
        out.append(run(steps))
    return out


def main():
    fixture = {"http2time": date_cases(), "jars": hand_picked() + random_jars()}
    text = json.dumps(fixture, ensure_ascii=True, indent=0)
    (HERE / "tests" / "fixtures" / "cookies.json").write_text(text + "\n", encoding="utf-8")
    headers = sum(1 for s in fixture["jars"] for step in s if step[0] == "get" and step[3] is not None)
    print(len(fixture["http2time"]), "dates,", len(fixture["jars"]), "jars,", headers, "Cookie headers")


if __name__ == "__main__":
    main()

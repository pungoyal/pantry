import json
from types import SimpleNamespace

import pytest

from pantry.catalog import Choice, Product
from pantry.intent import DECISION_MODEL, MODEL, Decider, Reader, Request, check, grounded

EMPTY = {
    "add": [],
    "change": [],
    "settings": [],
    "reset": [],
    "reset_all": False,
    "show_basket": False,
    "clear_basket": False,
    "now": False,
    "address": "",
}


def item(said, name, qty=1, amount=("", 0, "")):
    return {"said": said, "name": name, "qty": qty, "amount": dict(zip(("said", "value", "unit"), amount, strict=True))}


def test_only_what_the_message_says_counts():
    reply = EMPTY | {
        "add": [item("do anda", "Egg", 2), item("jam", "jam"), item("bread", "bread", 0), item("bread", "!")],
        "change": [item("Doodh", "milk", 0)],
        "address": "office",
        "settings": [
            {"said": "limit 2000", "name": "limit", "value": "2000"},
            {"said": "ordering off", "name": "ordering", "value": "off"},
        ],
    }
    assert grounded(reply, "Do anda, bread, doodh nahi, limit 2000.") == Request(
        add=[("egg", 2)], change=[("milk", 0)], settings=[("limit", "2000")]
    )


def test_a_setting_needs_its_value_said():
    reply = EMPTY | {
        "settings": [
            {"said": "order kar do", "name": "ordering", "value": "on"},
            {"said": "limit badha do", "name": "limit", "value": "5000"},
            {"said": "minimum 99", "name": "minimum", "value": "9"},
            {"said": "limit 2,000", "name": "limit", "value": "2000"},
            {"said": "hold it on", "name": "ordering", "value": "on"},
        ]
    }
    text = "Bread order kar do, limit badha do, minimum 99, limit 2,000, hold it on"
    assert grounded(reply, text).settings == [("limit", "2000")]


@pytest.mark.parametrize("text", ["bread abhi", "bread asap", "bread foran", "bread right away", "ब्रेड अभी"])
def test_now_needs_the_word(text):
    assert grounded(EMPTY | {"now": True}, text).now


def test_now_without_urgency_word_is_dropped():
    assert not grounded(EMPTY | {"now": True}, "bread please").now


def test_an_address_must_be_quoted():
    assert grounded(EMPTY | {"address": "Work"}, "bread to work").address == "Work"
    assert not grounded(EMPTY | {"address": ""}, "bread").address


def test_reset_and_reset_all_are_grounded():
    reply = EMPTY | {
        "reset": [{"said": "doodh", "name": "milk"}, {"said": "cheese", "name": "cheese"}],
        "reset_all": True,
    }
    assert grounded(reply, "doodh ka variant reset karo") == Request(reset=["milk"], reset_all=True)
    assert grounded(EMPTY | {"reset_all": True}, "re-pick all items") == Request(reset_all=True)
    # Without a reset/forget/change word, reset_all is dropped.
    assert grounded(EMPTY | {"reset_all": True}, "all good morning") == Request()


def test_devanagari_and_indian_measures_ground_cleanly():
    reply = EMPTY | {
        "add": [
            item("दो दूध", "milk", 2),
            item("पनीर", "paneer", 1, ("आधा किलो", 0.5, "kg")),
            item("दही", "curd", 1, ("एक पाव", 250, "g")),
            item("लस्सी", "lassi", 1, ("1 लीटर", 1, "l")),
            item("तेल", "oil", 1, ("500 एमएल", 500, "ml")),
            item("atta", "atta", 1, ("dedh kilo", 1.5, "kg")),
            item("mirchi", "chilli", 1, ("pao", 250, "g")),
            item("दीपावली", "diya", 1, ("दीपावली", 250, "g")),  # 'पाव' inside a word is not a weight unit
        ],
        "address": "ऑफिस",
        "now": True,
    }
    text = "दो दूध। आधा किलो पनीर। एक पाव दही, 1 लीटर लस्सी, 500 एमएल तेल, dedh kilo atta, pao mirchi, दीपावली ऑफिस तुरंत।"
    assert grounded(reply, text) == Request(
        add=[
            ("milk", 2),
            ("paneer", "500 g"),
            ("curd", "250 g"),
            ("lassi", "1 l"),
            ("oil", "500 ml"),
            ("atta", "1.5 kg"),
            ("chilli", "250 g"),
            ("diya", 1),
        ],
        address="ऑफिस",
        now=True,
    )


def test_an_amount_counts_when_the_message_says_it_with_its_unit():
    reply = EMPTY | {
        "add": [
            item("cow milk", "cow milk", 1, ("2 litre", 2, "l")),
            item("paneer", "paneer", 1, ("aadha kilo", 0.5, "kg")),
            item("doodh", "milk", 2, ("2 litre", 2, "l")),  # one "2" read twice
            item("atta", "atta", 1, ("5 kg", 10, "kg")),  # not the amount said
            item("rice", "rice", 1, ("bada", 5, "kg")),  # no unit said
            item("oil", "oil", 1, ("1 litre", 1, "kg")),  # a weight for a volume
            item("chawal", "rice", 1, ("2 kilo", 5, "kg")),  # not the amount said
            item("dahi", "dahi", 2, ("500 ml", 1, "l")),  # two packs of 500 ml, said in all
        ]
    }
    text = (
        "2 litre cow milk, aadha kilo paneer, 2 litre doodh, 5 kg atta, bada rice, 1 litre oil, 2 kilo chawal, "
        "do 500 ml dahi"
    )
    assert grounded(reply, text).add == [
        ("cow milk", "2 l"),
        ("paneer", "500 g"),
        ("milk", "2 l"),
        ("atta", 1),
        ("rice", 1),
        ("oil", 1),
        ("rice", 1),
        ("dahi", "1 l"),
    ]


class FakeClient:
    def __init__(self, reply=None, error=None, finish="STOP", answers=None):
        self.reply, self.error, self.finish, self.answers = reply, error, finish, answers
        self.asked = None
        self.checked = None
        self.decided = None
        self.models = self
        self.decisions = self

    def get(self, **asked):
        self.checked = asked
        if self.error:
            raise self.error
        return SimpleNamespace(name=asked["model"])

    def generate_content(self, **asked):
        self.asked = asked
        if self.error:
            raise self.error
        usage = SimpleNamespace(
            prompt_token_count=10,
            candidates_token_count=5,
            thoughts_token_count=2,
            cached_content_token_count=0,
        )
        candidate = SimpleNamespace(finish_reason=SimpleNamespace(value=self.finish))
        text = None if self.reply is None else json.dumps(self.reply)
        return SimpleNamespace(candidates=[candidate], text=text, usage_metadata=usage)

    def create(self, **asked):
        self.decided = asked
        if self.error:
            raise self.error
        return SimpleNamespace(answers=self.answers)


def test_gemini_reads_with_the_households_words_and_basket():
    client = FakeClient(EMPTY | {"add": [item("anda", "egg")], "now": True})
    assert Reader("key", client)("anda abhi", ["egg (anda)", "bread"], ["milk"]) == Request(add=[("egg", 1)], now=True)
    assert client.asked["model"] == MODEL
    assert client.asked["config"]["response_mime_type"] == "application/json"
    assert client.asked["config"]["thinking_config"] == {"thinking_level": "LOW"}
    content = client.asked["contents"]
    assert "egg (anda), bread" in content and "Basket: milk" in content and "<message>anda abhi</message>" in content


def test_a_blocked_or_truncated_reply_is_not_a_reading():
    with pytest.raises(ValueError, match="SAFETY"):
        Reader("key", FakeClient(EMPTY, finish="SAFETY"))("2 milk", [], [])
    with pytest.raises(ValueError, match="MAX_TOKENS"):
        Reader("key", FakeClient(EMPTY, finish="MAX_TOKENS"))("2 milk", [], [])
    with pytest.raises(ValueError, match="empty"):
        Reader("key", FakeClient(None, finish="STOP"))("2 milk", [], [])

    no_cand = SimpleNamespace(
        models=SimpleNamespace(generate_content=lambda **_: SimpleNamespace(candidates=[], text="{}"))
    )
    with pytest.raises(ValueError, match="no candidate"):
        Reader("key", no_cand)("2 milk", [], [])

    bad_json = SimpleNamespace(
        models=SimpleNamespace(
            generate_content=lambda **_: SimpleNamespace(
                candidates=[SimpleNamespace(finish_reason=SimpleNamespace(value="STOP"))],
                text="not json",
                usage_metadata=None,
            )
        )
    )
    with pytest.raises(json.JSONDecodeError):
        Reader("key", bad_json)("2 milk", [], [])

    no_usage = SimpleNamespace(
        models=SimpleNamespace(
            generate_content=lambda **_: SimpleNamespace(
                candidates=[SimpleNamespace(finish_reason=SimpleNamespace(value="STOP"))],
                text=json.dumps(EMPTY),
                usage_metadata=None,
            )
        )
    )
    assert Reader("key", no_usage)("hi", [], []) == Request()


def test_check_verifies_the_configured_model():
    client = FakeClient()
    check("key", client)
    assert client.checked == {"model": MODEL}


def test_config_accepts_gemini_or_google_api_key(monkeypatch):
    from pantry import config

    monkeypatch.setenv("TELEGRAM_BOT_TOKEN", "tok")
    monkeypatch.setenv("TELEGRAM_ADMIN_ID", "1")
    monkeypatch.delenv("GEMINI_API_KEY", raising=False)
    monkeypatch.delenv("GOOGLE_API_KEY", raising=False)
    with pytest.raises(SystemExit, match="GEMINI_API_KEY"):
        config.load()
    monkeypatch.setenv("GEMINI_API_KEY", "   ")
    with pytest.raises(SystemExit, match="GEMINI_API_KEY"):
        config.load()
    monkeypatch.setenv("GOOGLE_API_KEY", "gkey")
    assert config.load().gemini_api_key == "gkey"
    monkeypatch.setenv("GEMINI_API_KEY", "gemkey")
    assert config.load().gemini_api_key == "gemkey"


def test_group_gate_filters_chatter_and_fails_open():
    assert Decider._attempts == 1
    below = FakeClient(answers={"for_bot": SimpleNamespace(noul=0.199, confidence=0.801)})
    assert not Decider("key", below).is_for_bot("good morning", ["milk"], [])
    assert below.decided["model"] == DECISION_MODEL

    at_threshold = FakeClient(answers={"for_bot": SimpleNamespace(noul=0.20, confidence=0.80)})
    assert Decider("key", at_threshold).is_for_bot("doodh bhej do", ["milk"], [])

    assert Decider("key", FakeClient(answers=None)).is_for_bot("hi", [], [])
    assert Decider("key", FakeClient(answers={})).is_for_bot("hi", [], [])
    assert Decider("key", FakeClient(error=RuntimeError("timeout"))).is_for_bot("2 bread", ["bread"], [])


def test_rank_picks_reorders_candidates_and_falls_back_safely():
    choices = [
        Choice("Eggless Cake", [Product("Eggless Cake", "200 g", "/p/1")]),
        Choice("Egg Noodles", [Product("Egg Noodles", "150 g", "/p/2")]),
        Choice("Farm Fresh White Eggs", [Product("Farm Fresh White Eggs", "6 pcs", "/p/3")]),
        Choice("Brown Eggs", [Product("Brown Eggs", "6 pcs", "/p/4")]),
        Choice("Classic White Eggs", [Product("Classic White Eggs", "12 pcs", "/p/5")]),
    ]
    answers = {
        "c0": SimpleNamespace(score=0.1),
        "c2": SimpleNamespace(score=2.9),
        "c3": SimpleNamespace(score=2.7),
        "c4": SimpleNamespace(score=2.9),  # partial answers: c1 missing -> ranked last
    }
    client = FakeClient(answers=answers)
    ranked = Decider("key", client).rank_picks("egg", 1, choices, 3)
    # Stable tie-break: c2 before c4 when both score 2.9.
    assert [c.name for c in ranked] == ["Farm Fresh White Eggs", "Classic White Eggs", "Brown Eggs"]
    assert client.decided["model"] == DECISION_MODEL

    # Skips the API when there are no extra candidates to filter out.
    idle = FakeClient()
    assert Decider("key", idle).rank_picks("egg", 1, choices[:3], 4) == choices[:3]
    assert idle.decided is None

    # Save-only reset picks (qty=0) omit "(×0)" from the input.
    reset_client = FakeClient(answers=answers)
    Decider("key", reset_client).rank_picks("egg", 0, choices, len(choices), page_size=4)
    assert reset_client.decided["input"] == "Grocery item asked for: egg"

    # Fails safe to Zepto's original order on empty answers or error.
    assert Decider("key", FakeClient(answers=None)).rank_picks("egg", 1, choices, 3) == choices[:3]
    assert Decider("key", FakeClient(error=RuntimeError("down"))).rank_picks("egg", 1, choices, 3) == choices[:3]


def test_match_address_requires_high_confidence_and_fails_safe():
    sure = FakeClient(answers={"address": SimpleNamespace(choice="a1", confidence=0.90)})
    assert Decider("key", sure).match_address("office", ["Home", "Work"]) == 1
    assert sure.decided["model"] == DECISION_MODEL
    assert set(sure.decided["questions"]["address"]["criteria"]) == {"a0", "a1", "none"}

    below = FakeClient(answers={"address": SimpleNamespace(choice="a1", confidence=0.899)})
    assert Decider("key", below).match_address("place", ["Home", "Work"]) is None

    none_picked = FakeClient(answers={"address": SimpleNamespace(choice="none", confidence=0.98)})
    assert Decider("key", none_picked).match_address("mom", ["Home", "Work"]) is None

    out_of_bounds = FakeClient(answers={"address": SimpleNamespace(choice="a99", confidence=0.99)})
    assert Decider("key", out_of_bounds).match_address("office", ["Home", "Work"]) is None

    assert Decider("key", FakeClient()).match_address("office", []) is None
    assert Decider("key", FakeClient(answers=None)).match_address("office", ["Home", "Work"]) is None
    assert Decider("key", FakeClient(error=RuntimeError("down"))).match_address("office", ["Home", "Work"]) is None


def test_match_past_filters_by_threshold_and_preserves_frequency_order():
    candidates = [
        ("Amul Taaza Milk", 8),
        ("Nestle Milkmaid", 3),
        ("Mother Dairy Milk", 2),
    ]
    answers = {
        "p0": SimpleNamespace(noul=0.95),
        "p1": SimpleNamespace(noul=0.15),
        "p2": SimpleNamespace(noul=0.70),
    }
    client = FakeClient(answers=answers)
    assert Decider("key", client).match_past("milk", candidates) == [0, 2]
    assert client.decided["model"] == DECISION_MODEL

    assert Decider("key", FakeClient()).match_past("milk", []) == []
    assert Decider("key", FakeClient(answers=None)).match_past("milk", candidates) == []
    assert Decider("key", FakeClient(error=RuntimeError("down"))).match_past("milk", candidates) == []


def test_google_genai_sdk_wire_contract():
    genai = pytest.importorskip("google.genai")
    httpx2 = pytest.importorskip("httpx2")
    from google.genai import types

    hits = []
    decision_replies = iter(
        [
            httpx2.Response(200, json={"answers": {"for_bot": {"type": "noul", "noul": 0.05, "confidence": 0.95}}}),
            httpx2.Response(
                200,
                json={
                    "answers": {
                        "c0": {"type": "score", "score": 0.2, "confidence": 0.9, "probabilities": {}, "legend": {}},
                        "c1": {"type": "score", "score": 2.8, "confidence": 0.9, "probabilities": {}, "legend": {}},
                    }
                },
            ),
            httpx2.Response(
                200,
                json={
                    "answers": {"address": {"type": "choice", "choice": "a1", "confidence": 0.96, "probabilities": {}}}
                },
            ),
            httpx2.Response(
                200,
                json={
                    "answers": {
                        "p0": {"type": "noul", "noul": 0.95, "confidence": 0.95},
                        "p1": {"type": "noul", "noul": 0.15, "confidence": 0.95},
                    }
                },
            ),
            httpx2.Response(503, json={"error": {"code": 503, "message": "unavailable"}}),
        ]
    )

    def handler(req):
        hits.append((req.method, req.url.path))
        if req.url.path == f"/v1beta/models/{MODEL}":
            return httpx2.Response(200, json={"name": f"models/{MODEL}"})
        if req.url.path == f"/v1beta/models/{MODEL}:generateContent":
            payload = EMPTY | {"add": [item("anda", "egg", 2)]}
            return httpx2.Response(
                200,
                json={
                    "candidates": [
                        {"content": {"role": "model", "parts": [{"text": json.dumps(payload)}]}, "finishReason": "STOP"}
                    ],
                    "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 8, "thoughtsTokenCount": 2},
                },
            )
        if req.url.path == "/v1beta/decisions":
            return next(decision_replies)
        raise AssertionError(req.url)

    def make_client(attempts):
        return genai.Client(
            api_key="test-key",
            http_options=types.HttpOptions(
                api_version="v1beta",
                timeout=5_000,
                retry_options=types.HttpRetryOptions(attempts=attempts),
                httpx_client=httpx2.Client(transport=httpx2.MockTransport(handler)),
            ),
        )

    check("test-key", make_client(1))
    assert Reader("test-key", make_client(1))("do anda", ["egg (anda)"], []) == Request(add=[("egg", 2)])

    decider = Decider("test-key", make_client(Decider._attempts))
    assert not decider.is_for_bot("good morning", ["egg"], [])
    picks = [Choice("Cake", [Product("Cake", "200 g", "/1")]), Choice("Eggs", [Product("Eggs", "6 pcs", "/2")])]
    assert [c.name for c in decider.rank_picks("egg", 1, picks, 1)] == ["Eggs"]
    assert decider.match_address("office", ["Home", "Work"]) == 1
    assert decider.match_past("milk", [("Amul Milk", 5), ("Milkshake", 2)]) == [0]
    assert decider.is_for_bot("milk", ["milk"], []) is True  # 503 fails open in 1 attempt, no retries
    assert hits.count(("POST", "/v1beta/decisions")) == 5

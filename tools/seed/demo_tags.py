"""A few meaningful tags on the demo companies' records, through the owners' public APIs.

Each company gets its vocabulary (names and colors in Master data) and tags on some articles,
customers and suppliers, and, where those owners take part, on quotations, orders, purchase
orders, bills of materials and documents. Adding a tag twice changes nothing, so a rerun is safe.
"""

from urllib.parse import quote, urlencode

# (name, color) per language; the machine builders share their story, the others have their own.
VOCABULARY = {
    "de": [("Ersatzteil", "blue"), ("Sicherheitsteil", "red"), ("Schnelldreher", "green"),
           ("Stammkunde", "violet"), ("Rahmenvertrag", "teal"), ("Eilig", "orange"),
           ("Messe", "amber"), ("Serienmaschine", "gray")],
    "en": [("Spare part", "blue"), ("Safety part", "red"), ("Fast mover", "green"),
           ("Key account", "violet"), ("Framework agreement", "teal"), ("Urgent", "orange"),
           ("Trade fair", "amber"), ("Series machine", "gray")],
    "bookstore": [("Neuerscheinung", "green"), ("Bestseller", "amber"), ("Geschenkidee", "pink"),
                  ("Lesekreis", "violet"), ("Eilig", "orange")],
    "it-services": [("Nach Stunden", "blue"), ("Festpreis", "green"), ("Monatlich", "teal"),
                    ("Stammkunde", "violet")],
}
SAFETY_WORDS = ("sicherheit", "safety", "not-halt", "emergency", "lichtgitter", "light curtain")


def _tag(client, path, ids, *tags):
    ids = [str(i) for i in ids if i]
    for start in range(0, len(ids), 100):
        # An installation whose seed principal lacks the tag grants loads the rest untagged.
        status, _ = client.call("POST", path, {"ids": ids[start:start + 100], "add": list(tags)},
                                expect=(200, 403))
        if status == 403:
            return 0
    return len(ids)


def _article_ids(master, skus):
    ids = []
    for sku in skus:
        _, article = master.call("GET", f"/v1/articles:find-by-sku?{urlencode({'sku': sku})}")
        ids.append(article["id"])
    return ids


def _first(client, path, key, field, limit=3):
    status, page = client.call("GET", path, expect=(200, 403))
    if status == 403:
        return []
    return [item.get(field) if field else item for item in page.get(key, [])][:limit]


def tag(clients, data, partner_ids, profile):
    """Tags the loaded company's records; returns how many records got tags."""
    master = clients["master"]
    shop = profile == "bookstore"
    language = profile if profile in VOCABULARY else "de" if profile.endswith("-de") else "en"
    words = VOCABULARY[language]
    for name, color in words:
        master.call("PUT", f"/v1/tags/{quote(name, safe='')}", {"color": color}, expect=(200, 403))
    names = [name for name, _ in words]
    articles = data["articles"]
    customers = [p["code"] for p in data["partners"] if "customer" in p["roles"]]
    suppliers = [p["code"] for p in data["partners"] if "supplier" in p["roles"]]
    count = 0
    if shop:
        new, bestseller, gift, club, urgent = names
        count += _tag(master, "/v1/articles:tag", _article_ids(master, ["BUCH-1001", "BUCH-1008"]), new)
        count += _tag(master, "/v1/articles:tag", _article_ids(master, ["BUCH-1003", "BUCH-1005"]), bestseller)
        count += _tag(master, "/v1/articles:tag",
                      _article_ids(master, ["BUCH-1005", "SW-2002", "GS-3001"]), gift)
        count += _tag(master, "/v1/partners:tag", [partner_ids.get(c) for c in customers[:2]], club)
    elif profile == "it-services":
        hourly, fixed, monthly, key = names
        for name, skus in ((hourly, ("DL-1001", "DL-1002", "DL-1003")), (fixed, ("DL-1004", "DL-1007")),
                           (monthly, ("DL-1005", "DL-1006"))):
            count += _tag(master, "/v1/articles:tag", _article_ids(master, skus), name)
        return count + _tag(master, "/v1/partners:tag", [partner_ids.get(c) for c in customers[:2]], key)
    else:
        spare, safety, fast, key, framework, urgent, fair, series = names
        spares = [a["sku"] for a in articles if a["kind"] == "spare_part"]
        safe = [a["sku"] for a in articles if a["kind"] in ("spare_part", "bought_in_part")
                and any(word in a["name"].lower() for word in SAFETY_WORDS)]
        count += _tag(master, "/v1/articles:tag", _article_ids(master, spares[:12]), spare)
        count += _tag(master, "/v1/articles:tag", _article_ids(master, (safe or spares[12:16])[:6]), safety)
        count += _tag(master, "/v1/articles:tag", _article_ids(master, spares[:4]), fast)
        count += _tag(master, "/v1/partners:tag", [partner_ids.get(c) for c in customers[:4]], key)
        count += _tag(master, "/v1/partners:tag", [partner_ids.get(c) for c in suppliers[:3]], framework)
        if "sales" in clients:
            quotations = _first(clients["sales"], "/v1/sales/quotations?limit=2", "items", "id")
            count += _tag(clients["sales"], "/v1/sales/quotations:tag", quotations, fair)
        if "manufacturing" in clients:
            products = sorted({bom["sku"] for bom in _first(
                clients["manufacturing"], "/v1/manufacturing/boms?limit=25", "items", None, 25)
                if bom.get("usage") == "top_level"})
            count += _tag(clients["manufacturing"], "/v1/manufacturing/boms:tag", products[:3], series)
    if "sales" in clients:
        orders = [row["order"]["id"] for row in _first(
            clients["sales"], "/v1/sales/order-directory/combined?limit=2", "items", None)]
        count += _tag(clients["sales"], "/v1/sales/orders:tag", orders, urgent)
    if "procurement" in clients:
        purchases = _first(clients["procurement"], "/v1/procurement/order-purchase-orders?limit=2",
                           "items", "purchase_order_id")
        count += _tag(clients["procurement"], "/v1/procurement/order-purchase-orders:tag", purchases, urgent)
    if "documents" in clients and language in ("de", "en"):
        documents = _first(clients["documents"], "/v1/documents?limit=2", "items", "document_id")
        count += _tag(clients["documents"], "/v1/documents:tag", documents, framework)
    return count

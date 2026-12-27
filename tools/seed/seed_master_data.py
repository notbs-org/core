#!/usr/bin/env python3
"""Seed synthetic master data (units, partners, Articles with commercial facts) through the
Master Data HTTP API. Every name, place and mailbox is invented.

The same profile always produces the same data, and reruns only add what is missing:

    NABS_SEED_TOKEN=... python3 tools/seed/seed_master_data.py \\
        --tenant <uuid> --organization <uuid> --profile machine-builder

Inventory books as another person with NABS_SEED_WAREHOUSE_TOKEN; what that person may not do, the
token below does. The bearer token comes from --token-env (default NABS_SEED_TOKEN) or --token-file and needs
master-data.{unit,partner,article}.register, master-data.{partner,article}.read,
master-data.partner.roles.assign, master-data.article-commercial.write and
master-data.company-profile.{read,write} in that scope.

With --inventory-url the seed also books opening stock for some parts in the company's one
warehouse, creating one if the company has none
(inventory.stock-correction.write, inventory.warehouse.{read,write}); with --sales-url it creates and issues open
quotations (sales.quotation.{read,draft.write,issue}). With --procurement-url as well, the
machine-builder profiles (English, and machine-builder-de in German) get a few months of business on top (tools/seed/demo_history.py, listed in
tools/seed/README.md): it needs the grants of the people who sell, buy, receive, ship, invoice and
service, and with --documents-url it also files a few PDFs. Pictures of the most visible articles
(tools/seed/demo_images.py) need master-data.article-image.{read,write} and image storage. --into-empty-company refuses a company that
already has a company profile of its own, partners, articles or sales documents (exit status 3), and
reports "already_loaded" without changing anything when this profile is complete there.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from decimal import ROUND_HALF_UP, Decimal
from importlib import import_module
import json
import os
from pathlib import Path
import random
import re
import sys
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import Request, urlopen
from uuid import NAMESPACE_URL, uuid5
from datetime import datetime, timedelta, timezone

WORDS = Path(__file__).with_name("master_data_words.json")
GERMAN_WORDS = Path(__file__).with_name("master_data_words_de.json")
CODE = re.compile(r"^[A-Z0-9-]{1,32}$")
UNIT = "EA"
CURRENCY = "EUR"

# The services past Sales and Inventory this seed can fill; the platform runner passes their URLs
# only to a seed that names them here.
HISTORY_SERVICES = ("procurement", "documents", "manufacturing", "registry")
HISTORY_PROFILES = ("machine-builder", "machine-builder-de")
# The demo installation: the German company first (the installation's own company, the one a person
# sees after signing in), the English one second. The platform's runner loads each into its company.
DEMO_COMPANIES = ("machine-builder-de", "machine-builder")

# Codes and SKUs are numbered from a start; small-shop starts inside machine-builder's ranges on
# purpose, so the same codes exist in both tenants with different records.
PROFILES = {
    "machine-builder": {
        "seed": 633_001,
        "partners": {"customer": (10001, 56), "supplier": (20001, 26), "both": (30001, 4)},
        "articles": {"machine": (1001, 40), "spare_part": (2001, 160), "bought_in_part": (3001, 400)},
    },
    # The German demo company: its own German article names, mostly German-speaking partners.
    "machine-builder-de": {
        "seed": 633_003,
        "language": "de",
        "partners": {"customer": (10001, 56), "supplier": (20001, 26), "both": (30001, 4)},
        "articles": {"machine": (1001, 40), "spare_part": (2001, 160), "bought_in_part": (3001, 400)},
    },
    # The bookstore (tools/seed/bookstore.py): books, stationery and shelves, no machines.
    "bookstore": {"seed": 633_004, "language": "de"},
    # The IT service provider (tools/seed/it_services.py): hours and flat rates, no goods.
    "it-services": {"seed": 633_005, "language": "de"},
    "small-shop": {
        "seed": 633_002,
        "partners": {"customer": (10053, 9), "supplier": (20024, 5), "both": (30004, 1)},
        "articles": {"machine": (1039, 4), "spare_part": (2151, 26), "bought_in_part": (3381, 50)},
    },
}
# Companies whose data is written out in a module of their own instead of generated.
OWN_MODULES = {"bookstore": "bookstore", "it-services": "it_services"}
# The letterhead of each company: invented names, addresses, register entries and bank accounts.
COMPANIES = {
    "machine-builder": {
        "legal_name": "Example Machine Works GmbH",
        "address": {"street": "Musterstraße 12", "postal_code": "70565", "city": "Stuttgart", "country": "DE"},
        "contact_lines": ["Phone +49 711 000000-0", "info@machine-builder.example.com",
                          "www.machine-builder.example.com"],
        "vat_id": "DE000000001",
        "register_entry": "Amtsgericht Stuttgart HRB 000001",
        "bank": {"bank_name": "Beispielbank Stuttgart", "iban": "DE22600501010001234567", "bic": "SOLADEST600"},
        "footer_text": "Managing directors: Erika Beispiel, Max Muster",
        "accent_color": "#1F4E79",
    },
    "machine-builder-de": {
        "legal_name": "Musterwerk Maschinenbau GmbH",
        "address": {"street": "Beispielweg 7", "postal_code": "71634", "city": "Ludwigsburg", "country": "DE"},
        "contact_lines": ["Telefon +49 7141 000000-0", "info@musterwerk.example.com", "www.musterwerk.example.com"],
        "vat_id": "DE000000003",
        "register_entry": "Amtsgericht Stuttgart HRB 000003",
        "bank": {"bank_name": "Beispielbank Ludwigsburg", "iban": "DE22600501010001234567", "bic": "SOLADEST600"},
        "footer_text": "Geschäftsführung: Petra Beispiel, Jonas Muster",
        "accent_color": "#2E6B3F",
    },
    "small-shop": {
        "legal_name": "Kleinwerk Muster KG",
        "address": {"street": "Am Beispielhof 3", "postal_code": "90402", "city": "Nürnberg", "country": "DE"},
        "contact_lines": ["Phone +49 911 000000-0", "post@small-shop.example.org"],
        "vat_id": "DE000000002",
        "register_entry": "Amtsgericht Nürnberg HRA 000002",
        "bank": {"bank_name": "Musterbank Nürnberg", "iban": "DE80760500000007654321", "bic": "SSKNDE77XXX"},
        "accent_color": "#5A3E1B",
    },
}
PARTNER_PREFIX = {"customer": "K", "supplier": "L", "both": "KL"}
ROLES = {"customer": ["customer"], "supplier": ["supplier"], "both": ["customer", "supplier"]}
SKU_PREFIX = {"machine": "MCH", "spare_part": "SPR", "bought_in_part": "PRT", "service": "SRV"}
# Work the company does itself, sold per hour: (name, internal cost, sales price) per H.
SERVICES = [("Installation on site", 58, 95), ("Commissioning", 65, 110), ("Operator training", 50, 85),
            ("Electrical design", 62, 105), ("PLC programming", 68, 115)]
SERVICES_DE = [("Montage vor Ort", 58, 95), ("Inbetriebnahme", 65, 110), ("Bedienerschulung", 50, 85),
               ("Elektrokonstruktion", 62, 105), ("SPS-Programmierung", 68, 115)]
MARGIN = {"machine": (1.18, 1.42), "spare_part": (1.5, 2.2), "bought_in_part": (1.25, 1.6)}


def amount(value):
    """Canonical decimal text: two decimals below 1000, whole units above, no trailing zeros."""
    step = Decimal("1") if value >= 1000 else Decimal("0.01")
    text = format(Decimal(str(value)).quantize(step, rounding=ROUND_HALF_UP), "f")
    return text.rstrip("0").rstrip(".") if "." in text else text


def price(value, per="1", unit=UNIT):
    return {"amount": amount(value), "currency": CURRENCY, "per": {"value": per, "unit": unit}}


# Quantity breaks (#803): from this many pieces, this share of the single price.
BREAK_ARTICLES = 6
SALES_BREAKS = (("10", "0.95"), ("50", "0.9"))
PURCHASE_BREAKS = (("25", "0.94"), ("100", "0.88"))


def breaks(single, steps):
    return [{"from": {"value": quantity, "unit": single["per"]["unit"]},
             "price": price(Decimal(single["amount"]) * Decimal(share), single["per"]["value"],
                            single["per"]["unit"])}
            for quantity, share in steps]


def weighted(rng, pairs):
    values, weights = zip(*pairs)
    return rng.choices(values, weights=weights)[0]


def postal(rng, pattern):
    return "".join(str(rng.randrange(10)) if c == "#" else rng.choice("ABCDEFGHJKLMNPRSTVWX") if c == "Z" else c
                   for c in pattern)


def unique(rng, make, used):
    for _ in range(200):
        value = make()
        if value not in used:
            used.add(value)
            return value
    raise ValueError("word lists are too small for this profile")


def load_words(german=False):
    """The word lists; the German company's article names and country weights replace the English ones."""
    words = json.loads(WORDS.read_text(encoding="utf-8"))
    if german:
        extra = json.loads(GERMAN_WORDS.read_text(encoding="utf-8"))
        for country, weight in extra.pop("countries_weight").items():
            words["countries"][country] = {**words["countries"][country], "weight": weight}
        words.update({key: value for key, value in extra.items() if key != "comment"})
    return words


def generate(profile_name, words=None):
    """Return the deterministic partners and Articles of a profile."""
    if profile_name in OWN_MODULES:
        data = import_module(OWN_MODULES[profile_name]).data()
        validate(data)
        return data
    profile = PROFILES[profile_name]
    german = profile.get("language") == "de"
    words = words or load_words(german)
    rng = random.Random(profile["seed"])
    countries = words["countries"]
    categories = list(words["supplier_categories"])
    stems, names = set(), set()

    def address(country):
        place = countries[country]
        return {"street": f"{rng.choice(place['streets'])} {rng.randint(1, 140)}",
                "postal_code": postal(rng, place["postal"]), "city": rng.choice(place["cities"]),
                "country": country}

    partners = []
    supplier_index = 0
    for group in ("customer", "supplier", "both"):
        start, count = profile["partners"][group]
        role = "customer" if group == "customer" else "supplier"
        for number in range(start, start + count):
            code = f"{PARTNER_PREFIX[group]}-{number}"
            country = weighted(rng, [(key, value["weight"]) for key, value in countries.items()])
            place = countries[country]
            language = place["language"]
            stem = unique(rng, lambda: rng.choice(words["stem_heads"]) + rng.choice(words["stem_tails"]), stems)
            category = None
            if role == "supplier":
                category = categories[supplier_index % len(categories)]
                supplier_index += 1
                sector = words["supplier_categories"][category][language]
            else:
                sector = rng.choice(words["customer_sectors"][language])
            name = unique(rng, lambda: f"{stem} {sector} {rng.choice(place['forms'])}", names)
            department = rng.choice(words["departments"][role][language])
            mailbox = re.sub(r"[^a-z]+", "-", department.lower()).strip("-")
            domain = "example.com" if number % 2 else "example.org"
            billing = address(country)
            delivery = billing if rng.random() < 0.75 else address(country)
            partners.append({
                "code": code, "name": name, "roles": ROLES[group], "category": category,
                "profile": {
                    "contact": f"{department} <{mailbox}.{code.lower()}@{domain}>",
                    "address": billing, "delivery_address": delivery,
                    "payment_days": weighted(rng, words["payment_days"][role]),
                    "currency": place["currency"], "language": language,
                },
            })

    suppliers = {category: [p["code"] for p in partners if p["category"] == category] for category in categories}
    all_suppliers = [p["code"] for p in partners if p["category"]]

    def supplier_for(category):
        return rng.choice(suppliers.get(category) or all_suppliers)

    def lead_time(category, low=2, high=60):
        first, last = words["supplier_categories"][category]["lead_time"]
        return rng.randint(max(low, first), min(high, last))

    def commercial(kind, cost, per="1"):
        margin = rng.uniform(*MARGIN[kind])
        purchase = price(cost, per)
        sales = price(max(cost * margin, float(purchase["amount"]) * 1.05 + 0.01), per)
        return {"kind": kind, "sales_price": sales, "purchase_price": purchase}

    articles = []
    machine_series = []
    start, count = profile["articles"]["machine"]
    combos = [(family, index) for family in words["machines"] for index in range(len(family["sizes"]))]
    for number, (family, index) in zip(range(start, start + count), rng.sample(combos, count)):
        series = f"{family['series']} {family['sizes'][index]}"
        machine_series.append(series)
        low, high = family["cost"]
        cost = low + (high - low) * index / (len(family["sizes"]) - 1) * rng.uniform(0.85, 1.0)
        articles.append({"sku": f"{SKU_PREFIX['machine']}-{number}", "name": f"{family['name']} {series}",
                         **commercial("machine", round(cost, -2))})

    def parts(kind, families, count, start, name):
        combos = [(family, a, b) for family in families for a in range(len(family["a"]))
                  for b in range(len(family.get("b", machine_series)))]
        for number, (family, a, b) in zip(range(start, start + count), rng.sample(combos, count)):
            text = name(family, a, b)
            low, high = family["price"]
            cost = (low + (high - low) * (a + 1) / len(family["a"])) * rng.uniform(0.8, 1.1)
            category = family["category"]
            facts = commercial(kind, cost, family.get("per", "1"))
            facts["preferred_supplier"] = {"supplier": supplier_for(category),
                                           "lead_time_days": lead_time(category, high=30 if kind == "spare_part" else 60)}
            articles.append({"sku": f"{SKU_PREFIX[kind]}-{number}", "name": text, **facts})

    start, count = profile["articles"]["spare_part"]
    # Spare parts fit one of this company's machines; bought-in parts are catalog items.
    parts("spare_part", words["spare_parts"], count, start,
          lambda family, a, b: f"{family['name']} {family['a'][a]} {'für' if german else 'for'} {machine_series[b]}")
    start, count = profile["articles"]["bought_in_part"]
    parts("bought_in_part", words["bought_in_parts"], count, start,
          lambda family, a, b: f"{family['name']} {family['a'][a]} {family['b'][b]}")
    # Quantity breaks on the first few parts priced per piece; computed, not drawn, so the rest of
    # the data stays the same.
    priced_per_piece = [a for a in articles if a["kind"] in ("spare_part", "bought_in_part")
                        and a["sales_price"]["per"]["value"] == "1"]
    for item in priced_per_piece[:BREAK_ARTICLES]:
        item["sales_price_breaks"] = breaks(item["sales_price"], SALES_BREAKS)
        item["purchase_price_breaks"] = breaks(item["purchase_price"], PURCHASE_BREAKS)
    # Services come last and draw nothing at random, so the goods above stay the same.
    for number, (name, cost, sales) in enumerate(SERVICES_DE if german else SERVICES, start=5001):
        articles.append({"sku": f"{SKU_PREFIX['service']}-{number}", "name": name, "kind": "service",
                         "sales_price": price(sales, unit="H"), "purchase_price": price(cost, unit="H")})
    data = {"partners": partners, "articles": articles, "company": COMPANIES[profile_name]}
    validate(data)
    return data


def validate(data):
    codes = [p["code"] for p in data["partners"]]
    skus = [a["sku"] for a in data["articles"]]
    suppliers = {p["code"] for p in data["partners"] if "supplier" in p["roles"]}
    for values in (codes, skus):
        if len(set(values)) != len(values) or not all(CODE.match(value) for value in values):
            raise ValueError("codes and SKUs must be unique and match ^[A-Z0-9-]{1,32}$")
    for item in data["partners"] + data["articles"]:
        if not 1 <= len(item["name"]) <= 120:
            raise ValueError(f"{item.get('code') or item['sku']}: name must have 1-120 characters")
    for article in data["articles"]:
        if Decimal(article["sales_price"]["amount"]) <= Decimal(article["purchase_price"]["amount"]):
            raise ValueError(f"{article['sku']}: sales price must exceed the purchase price")
        supplier = article.get("preferred_supplier")
        if article["kind"] == "bought_in_part" and not (
                supplier and supplier["supplier"] in suppliers and 2 <= supplier["lead_time_days"] <= 60):
            raise ValueError(f"{article['sku']}: bought-in parts need a supplier and 2-60 days lead time")


def counts(data):
    roles = [role for partner in data["partners"] for role in partner["roles"]]
    kinds = [article["kind"] for article in data["articles"]]
    return {"partners": len(data["partners"]), "customers": roles.count("customer"),
            "suppliers": roles.count("supplier"), "articles": len(kinds),
            **{kind: kinds.count(kind) for kind in (*SKU_PREFIX, "goods")}}


class SeedError(Exception):
    pass


class Client:
    def __init__(self, base_url, tenant, organization, token, person=None):
        """With `person`, the token of who does the work; `token` stands in where they may not."""
        self.base, self.person = base_url.rstrip("/"), person
        self.headers = {"Accept": "application/json", "Authorization": f"Bearer {token}",
                        "X-Nabs-Tenant": tenant, "X-Nabs-Organization": organization}

    def call(self, method, path, body=None, expect=(200,), content_type=None, headers=None):
        headers = {**self.headers, **(headers or {})}
        if self.person:
            headers["Authorization"] = f"Bearer {self.person}"
        data = None
        if content_type is not None:
            headers["Content-Type"] = content_type
            data = body
        elif body is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(body).encode()
        for attempt in range(5):
            try:
                with urlopen(Request(self.base + path, data=data, headers=headers, method=method),
                             timeout=20) as response:
                    status, raw = response.status, response.read()
            except HTTPError as error:
                status, raw = error.code, error.read()
            except (URLError, TimeoutError, ConnectionError) as error:
                if attempt == 4:
                    raise SeedError(f"{method} {path}: {error}") from None
                time.sleep(0.5 * 2 ** attempt)
                continue
            if status == 503 and attempt < 4:
                time.sleep(0.5 * 2 ** attempt)
                continue
            if status == 403 and self.person:
                headers["Authorization"] = self.headers["Authorization"]
                continue
            payload = json.loads(raw) if raw else None
            if status not in expect:
                detail = payload.get("detail") or payload.get("title") if isinstance(payload, dict) else ""
                raise SeedError(f"{method} {path} answered {status}: {detail}")
            return status, payload
        raise SeedError(f"{method} {path}: unavailable")


def list_partners(client):
    found, after = {}, None
    while True:
        query = {"limit": 50, **({"after": after} if after else {})}
        _, page = client.call("GET", f"/v1/partners?{urlencode(query)}")
        found.update((partner["code"], partner) for partner in page["items"])
        after = page["next_after"]
        if not after:
            return found


def seed(client, data, workers=4):
    stats = {"units_created": 0, "partners_created": 0, "roles_added": 0,
             "articles_created": 0, "commercial_set": 0, "company_profile_created": 0}
    status, profile = client.call("GET", "/v1/company-profile", expect=(200, 404))
    if status == 404:
        status, _ = client.call("PUT", "/v1/company-profile", {"expected_revision": 0, **data["company"]},
                                expect=(200, 409))
        stats["company_profile_created"] += status == 200
    elif data["company"].get("prices_include_vat") and not profile.get("prices_include_vat"):
        # A profile from before the seed would read the shop's prices as net.
        kept = {key: profile[key] for key in (*data["company"], "logo") if profile.get(key) is not None}
        if "logo" in kept:
            kept["logo"] = {key: kept["logo"][key] for key in ("document_id", "version")}
        client.call("PUT", "/v1/company-profile", {
            **kept, "expected_revision": profile["revision"], "prices_include_vat": True})
    for unit in (UNIT, "H", *data.get("units", ())):
        status, _ = client.call("POST", "/v1/units:register", {"code": unit}, expect=(201, 409))
        stats["units_created"] += status == 201

    existing = list_partners(client)
    ids = {}
    for partner in data["partners"]:
        command = {key: partner[key] for key in ("code", "name", "roles", "profile")}
        current = existing.get(partner["code"])
        if current is None:
            status, current = client.call("POST", "/v1/partners:register", command, expect=(201, 409))
            if status == 409:
                current = list_partners(client)[partner["code"]]
            else:
                stats["partners_created"] += 1
        revision = current["revision"]
        for role in partner["roles"]:
            if role not in current["roles"]:
                client.call("POST", f"/v1/partners/{current['id']}/assign-role",
                            {"expected_revision": revision, "role": role}, expect=(204,))
                revision += 1
                stats["roles_added"] += 1
        ids[partner["code"]] = current["id"]

    def article(item):
        status, current = client.call("GET", f"/v1/articles:find-by-sku?{urlencode({'sku': item['sku']})}",
                                      expect=(200, 404))
        created = False
        if status == 404:
            status, current = client.call("POST", "/v1/articles:register",
                                          {"sku": item["sku"], "name": item["name"]}, expect=(201, 409))
            if status == 409:
                _, current = client.call("GET", f"/v1/articles:find-by-sku?{urlencode({'sku': item['sku']})}")
            created = status == 201
        facts = {key: item[key] for key in ("kind", "sales_price", "purchase_price",
                                            "sales_price_breaks", "purchase_price_breaks") if key in item}
        if "preferred_supplier" in item:
            supplier = item["preferred_supplier"]
            facts["preferred_supplier"] = {"partner_id": ids[supplier["supplier"]],
                                           "lead_time_days": supplier["lead_time_days"]}
        stored = current.get("commercial") or {}
        # Facts this data set does not name (minimum stock, serial numbers, VAT rate) stay as they are.
        kept = {"updated_at", "updated_by", "minimum_stock", "serial_numbered", "lot_tracked",
                "vat_percent"}
        if {key: stored.get(key) for key in facts} != facts or set(facts) != set(stored) - kept:
            client.call("POST", f"/v1/articles/{current['id']}/set-commercial",
                        {"expected_revision": current["revision"], **facts})
            return created, True
        return created, False

    with ThreadPoolExecutor(max_workers=workers) as pool:
        for created, changed in pool.map(article, data["articles"]):
            stats["articles_created"] += created
            stats["commercial_set"] += changed
    stats["partner_ids"] = ids
    return stats


def flow(profile_name, data):
    """Opening stock and open quotations for the quotation → shipment flow, the same every run.

    About a third of the spare and bought-in parts are in stock; machines are not, so an order
    for one needs a purchase. The first quotation offers a machine with spare parts and
    commissioning, the second only parts in stock, so it can be shipped at once."""
    if profile_name in OWN_MODULES:
        own = import_module(OWN_MODULES[profile_name])
        return {"stock": {sku: count for sku, (count, _) in own.stock().items()},
                "quotations": [{"id": own.quotation_id()}]}
    rng = random.Random(PROFILES[profile_name]["seed"] + 1)
    stock = {}
    for article in data["articles"]:
        if article["kind"] in ("spare_part", "bought_in_part") and rng.random() < 0.34:
            low, high = (2, 12) if article["kind"] == "spare_part" else (20, 400)
            stock[article["sku"]] = rng.randint(low, high)
    by_kind = lambda kind: [a["sku"] for a in data["articles"] if a["kind"] == kind]
    stocked = [sku for sku in by_kind("spare_part") if stock.get(sku, 0) >= 4]
    customers = [p["code"] for p in data["partners"]
                 if "customer" in p["roles"] and p["profile"]["currency"] == CURRENCY]
    each = lambda value: {"value": str(value), "unit": UNIT}
    quotations = [
        {"customer": customers[0], "lines": [
            {"sku": by_kind("machine")[0], "quantity": each(1)},
            {"sku": by_kind("spare_part")[0], "quantity": each(4)},
            {"sku": by_kind("service")[1], "quantity": {"value": "4", "unit": "H"}}]},
        {"customer": customers[1], "lines": [
            {"sku": sku, "quantity": each(2)} for sku in stocked[:2]]},
    ]
    for number, quotation in enumerate(quotations, start=1):
        quotation["id"] = str(uuid5(NAMESPACE_URL, f"https://notbs.org/seed/{profile_name}/quotation/{number}"))
    return {"stock": stock, "quotations": quotations}


def first(client, path):
    _, page = client.call("GET", f"{path}?limit=1")
    return bool(page["items"])


def company_state(clients, data, plan, history=None):
    """"empty", "loaded" (this profile, complete), "partial" (this profile) or "other"."""
    master, sales = clients["master"], clients.get("sales")
    status, profile = master.call("GET", "/v1/company-profile", expect=(200, 404))
    if status == 200 and profile.get("legal_name") == data["company"]["legal_name"]:
        if sales is None:
            return "partial"
        found = [sales.call("GET", f"/v1/sales/quotations/{q['id']}", expect=(200, 404))[1]
                 for q in plan["quotations"]]
        done = all(quotation and quotation.get("status") != "draft" for quotation in found)
        if done and history is not None:
            done = history.present() == "present"
        return "loaded" if done else "partial"
    used = status == 200 or first(master, "/v1/partners") or first(master, "/v1/articles")
    if sales is not None and not used:
        used = first(sales, "/v1/sales/quotations") or first(sales, "/v1/sales/orders")
    return "other" if used else "empty"


def book_stock(client, stock, german=False, warehouse=None):
    """Opening stock through a stock import: checked, then applied; unchanged rows book nothing.
    A company without a warehouse gets one, so that the stock has a place."""
    if not client.call("GET", "/v1/inventory/warehouses?limit=1")[1]["rows"]:
        code, name = warehouse or ("MAIN", "Hauptlager" if german else "Main warehouse")
        client.call("POST", "/v1/inventory/warehouses", {"code": code, "name": name}, expect=(201,))
    reason = "Anfangsbestand" if german else "Opening stock"
    rows = ["sku,quantity,reason"] + [f"{sku},{quantity},{reason}" for sku, quantity in sorted(stock.items())]
    _, checked = client.call("POST", "/v1/inventory/stock-imports", "\n".join(rows).encode() + b"\n",
                             expect=(201,), content_type="text/csv")
    errors = checked["check"]["counts"].get("error", 0)
    if errors:
        raise SeedError(f"stock import: {errors} rows refused")
    _, applied = client.call("POST", f"/v1/inventory/stock-imports/{checked['id']}/apply")
    return applied["result"]["counts"].get("booked", 0)


def open_quotations(client, plan, partner_ids):
    """Create and issue each quotation; a rerun finds them and issues only drafts."""
    issued = 0
    valid_until = (datetime.now(timezone.utc) + timedelta(days=30)).isoformat()
    for quotation in plan["quotations"]:
        offer = {"customer_id": partner_ids[quotation["customer"]], "lines": quotation["lines"]}
        _, current = client.call("POST", "/v1/sales/quotations", {"id": quotation["id"], "offer": offer},
                                 expect=(200, 201))
        if current["status"] == "draft":
            client.call("POST", f"/v1/sales/quotations/{quotation['id']}/issue",
                        {"expected_revision": current["revision"], "valid_until": valid_until})
            issued += 1
    return issued


def read_token(args):
    if args.token_file:
        return Path(args.token_file).read_text(encoding="utf-8").strip()
    value = os.environ.get(args.token_env, "").strip()
    if not value:
        raise SeedError(f"set {args.token_env} or pass --token-file")
    return value


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base-url", default="http://127.0.0.1:8080")
    parser.add_argument("--tenant")
    parser.add_argument("--organization")
    parser.add_argument("--profile", choices=sorted(PROFILES), required=True)
    parser.add_argument("--token-env", default="NABS_SEED_TOKEN", help="environment variable with the bearer token")
    parser.add_argument("--token-file", help="file with the bearer token")
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--inventory-url", help="also book opening stock through this Inventory")
    parser.add_argument("--sales-url", help="also create and issue open quotations through this Sales")
    parser.add_argument("--procurement-url", help="with Inventory and Sales: also load months of business")
    parser.add_argument("--documents-url", help="with the history: also file a few PDFs in Documents")
    parser.add_argument("--manufacturing-url", help="with the history: also author bills of materials")
    parser.add_argument("--registry-url", help="with the history: switch on optional functions, record some hours")
    parser.add_argument("--into-empty-company", action="store_true",
                        help="refuse a company with data of its own; report a complete earlier run")
    parser.add_argument("--dry-run", action="store_true", help="generate and check the data without calling the API")
    parser.add_argument("--json", action="store_true", help="print the summary as JSON")
    args = parser.parse_args(argv)
    if not args.dry_run and not (args.tenant and args.organization):
        parser.error("--tenant and --organization are required unless --dry-run is given")
    started = time.monotonic()
    data = generate(args.profile)
    plan = flow(args.profile, data)
    summary = {"profile": args.profile, **counts(data), "state": "loaded"}
    if args.inventory_url:
        summary["stocked_articles"] = len(plan["stock"])
    if args.sales_url:
        summary["quotations"] = len(plan["quotations"])
    history_roles = None
    if args.profile in HISTORY_PROFILES and args.procurement_url and args.inventory_url and args.sales_url:
        import demo_history
        # Adds the stock the history needs to the opening stock.
        history_roles = demo_history.plan(data, plan["stock"])
        summary["stocked_articles"] = len(plan["stock"])
    try:
        if not args.dry_run:
            token = read_token(args)
            warehouse = os.environ.get("NABS_SEED_WAREHOUSE_TOKEN")
            clients = {name: Client(url, args.tenant, args.organization, token,
                                    warehouse if name == "inventory" else None) for name, url in (
                ("master", args.base_url), ("inventory", args.inventory_url), ("sales", args.sales_url),
                ("procurement", args.procurement_url), ("documents", args.documents_url),
                ("manufacturing", args.manufacturing_url), ("registry", args.registry_url)) if url}
            history = None
            if history_roles is not None:
                history = demo_history.History(clients, data, {}, profile=args.profile,
                                               language=PROFILES[args.profile].get("language", "en"))
            state = company_state(clients, data, plan, history) if args.into_empty_company else None
            if state == "other":
                print("seed refused: the company already has data of its own; "
                      "load the seed only into an empty company", file=sys.stderr)
                sys.exit(3)
            if state == "loaded":
                summary["state"] = "already_loaded"
            else:
                stats = seed(clients["master"], data, max(1, args.workers))
                ids = stats.pop("partner_ids")
                summary.update(stats)
                shop = args.profile == "bookstore"
                if "inventory" in clients and plan["stock"]:
                    summary["stock_booked"] = book_stock(clients["inventory"], plan["stock"],
                                                         PROFILES[args.profile].get("language") == "de",
                                                         ("LADEN", "Laden") if shop else None)
                if shop:
                    import bookstore
                    warehouse = None
                    if "inventory" in clients:
                        rows = clients["inventory"].call("GET", "/v1/inventory/warehouses?limit=1")[1]["rows"]
                        warehouse = rows[0]["id"] if rows else None
                    summary["shop"] = bookstore.Bookstore(clients, ids).run(data, warehouse)
                elif args.profile == "it-services":
                    import it_services
                    summary["it_services"] = it_services.ItServices(clients, ids).run(data)
                elif "sales" in clients:
                    summary["quotations_issued"] = open_quotations(clients["sales"], plan, ids)
                if history is not None:
                    history.ids = ids
                    found = history.present()
                    if found == "partial":
                        raise SeedError("the demo history stopped half-way earlier; reset the company and load again")
                    if found == "absent":
                        placed = [(sku, quantity // 2) for sku, quantity in sorted(plan["stock"].items())
                                  if sku in history_roles["minimum_above"]]
                        summary["history"] = history.run(history_roles, placed)
                import demo_tags
                summary["tagged"] = demo_tags.tag(clients, data, ids, args.profile)
                import demo_images
                try:
                    summary["images"] = demo_images.attach(
                        clients["master"], data, args.profile,
                        None if args.profile in OWN_MODULES else load_words(PROFILES[args.profile].get("language") == "de"))
                except SeedError as error:
                    # Pictures are a nicety: an unavailable image store does not stop the demo.
                    summary["images_error"] = str(error)
    except SeedError as error:
        sys.exit(f"seed failed: {error}")
    except Exception as error:  # noqa: BLE001 - the history's own errors, reported like the seed's
        if type(error).__name__ != "HistoryError":
            raise
        sys.exit(f"seed failed: {error}")
    summary["seconds"] = round(time.monotonic() - started, 1)
    if args.json:
        print(json.dumps(summary, sort_keys=True))
        return summary
    print(f"Profile {summary['profile']}: {summary['partners']} partners "
          f"({summary['customers']} customers, {summary['suppliers']} suppliers), {summary['articles']} articles "
          f"({summary['goods']} goods, {summary['machine']} machines, {summary['spare_part']} spare parts, "
          f"{summary['bought_in_part']} bought-in parts, {summary['service']} services)")
    if summary["state"] == "already_loaded":
        print("Already loaded: this profile is complete in the company; nothing changed")
    elif not args.dry_run:
        print(f"Created {summary['units_created']} units, {summary['partners_created']} partners, "
              f"{summary['articles_created']} articles, {summary['company_profile_created']} company profiles; added {summary['roles_added']} roles; "
              f"set commercial facts on {summary['commercial_set']} articles")
    return summary


if __name__ == "__main__":
    main()

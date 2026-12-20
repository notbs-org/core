"""The bookstore demo company (profile `bookstore`): a small bookshop run by two people, the sales
floor and the back room. Everything is invented. It shows that nothing in the services is made for
machines: books and pens are ordinary articles of the kind `goods`; ISBN, author and publisher are
attributes of the article class "Buch", colour and brand those of "Schreibwaren"; a gift card has
none. The shop's one warehouse has shelves (the locations of its layout), and most of the opening
stock lies on them. A wholesaler supplies books and stationery; below its minimum stock an article
is proposed for reordering. Own assembly stays off, so nothing of manufacturing shows.

Loaded by seed_master_data.py --profile bookstore with the same flags as the other profiles."""
from datetime import datetime, timedelta, timezone
from decimal import Decimal
from uuid import NAMESPACE_URL, uuid5

PROFILE = "bookstore"
UNIT = "EA"

COMPANY = {
    "legal_name": "Buchhandlung am Beispielplatz",
    "address": {"street": "Beispielplatz 4", "postal_code": "79098", "city": "Freiburg", "country": "DE"},
    "contact_lines": ["Telefon +49 761 000000-0", "laden@beispielplatz.example.org"],
    "vat_id": "DE000000004",
    "register_entry": "Amtsgericht Freiburg HRA 000004",
    "bank": {"bank_name": "Beispielbank Freiburg", "iban": "DE22600501010001234567", "bic": "SOLADEST600"},
    "footer_text": "Inhaberin: Lena Beispiel",
    "accent_color": "#7A3B2E",
}

WHOLESALER, CARDS = "L-20001", "L-20002"


def _address(street, postal_code, city):
    return {"street": street, "postal_code": postal_code, "city": city, "country": "DE"}


def _partner(code, name, roles, contact, address, payment_days):
    return {"code": code, "name": name, "roles": roles, "profile": {
        "contact": contact, "address": address, "delivery_address": address,
        "payment_days": payment_days, "currency": "EUR", "language": "de"}}


PARTNERS = [
    _partner(WHOLESALER, "Buchgroßhandel Musterlieferant GmbH", ["supplier"],
             "Bestellannahme <bestellung.l-20001@example.com>", _address("Lagerstraße 10", "70376", "Stuttgart"), 30),
    _partner(CARDS, "Kartenmanufaktur Beispiel KG", ["supplier"],
             "Vertrieb <vertrieb.l-20002@example.org>", _address("Papierweg 2", "79100", "Freiburg"), 14),
    *(_partner(f"K-{10001 + index}", name, ["customer"], f"{name} <kunde.k-{10001 + index}@example.org>",
               _address(street, "79098", "Freiburg"), 0)
      for index, (name, street) in enumerate((
          ("Erika Beispiel", "Lindenweg 3"), ("Jonas Muster", "Am Bach 12"), ("Petra Probe", "Gartenstraße 7"),
          ("Max Mustermann", "Schulgasse 1"), ("Anna Beispiel", "Wiesenweg 9"),
          ("Leseclub Beispielviertel e. V.", "Kirchplatz 2"))))
]


def isbn(body):
    """An ISBN-13 from its first twelve digits, with the check digit, as 978-3-…."""
    digits = [int(c) for c in body if c.isdigit()]
    check = (10 - sum(d * (3 if i % 2 else 1) for i, d in enumerate(digits)) % 10) % 10
    return f"{body}-{check}"


# Books: (SKU, title, author, publisher, ISBN body, purchase, sales price, minimum, opening stock,
# shelf of the opening stock). Synthetic ISBNs in a range no publisher uses.
BOOKS = [
    ("BUCH-1001", "Der stille Hafen", "Erika Beispiel", "Verlag Lindenblatt", "978-3-00-000101", "13.20", "22", 3, 5, "VR-ROMANE"),
    ("BUCH-1002", "Sommer am Kanal", "Jonas Muster", "Verlag Lindenblatt", "978-3-00-000102", "11.40", "19", 2, 1, "VR-ROMANE"),
    ("BUCH-1003", "Die Uhr im Turm", "Petra Probe", "Kranich Verlag", "978-3-00-000103", "14.40", "24", 2, 4, "VR-KRIMI"),
    ("BUCH-1004", "Nebel über Altstadt", "Max Mustermann", "Kranich Verlag", "978-3-00-000104", "10.80", "18", 2, 2, "VR-KRIMI"),
    ("BUCH-1005", "Der kleine Bär und der Mond", "Anna Beispiel", "Wolkenhaus Kinderbuch", "978-3-00-000105", "8.40", "14", 3, 6, "VR-KINDER"),
    ("BUCH-1006", "Fünf Freunde im Garten", "Lena Probe", "Wolkenhaus Kinderbuch", "978-3-00-000106", "7.80", "13", 2, 3, "VR-KINDER"),
    ("BUCH-1007", "Brot backen für Anfänger", "Tom Beispiel", "Verlag Lindenblatt", "978-3-00-000107", "15.00", "25", 1, 2, "LAGER"),
    ("BUCH-1008", "Wege durch den Schwarzwald", "Clara Muster", "Kranich Verlag", "978-3-00-000108", "16.80", "28", 1, 0, None),
]
# Other goods: (SKU, name, colour, brand, purchase, sales price, minimum, stock, shelf); a gift card
# has no attributes at all.
STATIONERY = [
    ("SW-2001", "Kugelschreiber, blau", "Blau", "Schreibgut", "0.90", "2.50", 10, 24, "VR-KASSE"),
    ("SW-2002", "Füller mit Patronen", "Schwarz", "Schreibgut", "7.20", "14.90", 3, 4, "VR-KASSE"),
    ("SW-2003", "Notizbuch A5, liniert", "Rot", "Papierwerk", "3.10", "6.90", 5, 3, "VR-KASSE"),
    ("SW-2004", "Wandkalender 2027", None, "Papierwerk", "6.00", "12.95", 2, 5, "LAGER"),
]
GIFT_CARD = ("GS-3001", "Geschenkkarte mit Umschlag", "1.20", "3.50", 10, 30, "VR-KASSE")

SHELVES = [("VR-ROMANE", "Verkaufsraum · Romane"), ("VR-KRIMI", "Verkaufsraum · Krimis"),
           ("VR-KINDER", "Verkaufsraum · Kinderbuch"), ("VR-KASSE", "Verkaufsraum · Kasse"),
           ("LAGER", "Lager hinten")]


def uuid(kind, key):
    return str(uuid5(NAMESPACE_URL, f"https://notbs.org/seed/{PROFILE}/{kind}/{key}"))


def price(amount):
    """Canonical decimal text, as the API expects it: no trailing zeros."""
    return {"amount": format(Decimal(amount).normalize(), "f"), "currency": "EUR", "per": {"value": "1", "unit": UNIT}}


def each(value):
    return {"value": str(value), "unit": UNIT}


def articles():
    """The shop's articles in the shape seed_master_data.seed() registers."""
    items = []
    for sku, title, _, _, _, buy, sell, minimum, _, _ in BOOKS:
        items.append({"sku": sku, "name": title, "kind": "goods", "purchase_price": price(buy),
                      "sales_price": price(sell), "vat_percent": "7", "minimum_stock": each(minimum),
                      "preferred_supplier": {"supplier": WHOLESALER, "lead_time_days": 2}})
    for sku, name, _, _, buy, sell, minimum, _, _ in STATIONERY:
        items.append({"sku": sku, "name": name, "kind": "goods", "purchase_price": price(buy),
                      "sales_price": price(sell), "minimum_stock": each(minimum),
                      "preferred_supplier": {"supplier": WHOLESALER, "lead_time_days": 2}})
    sku, name, buy, sell, minimum, _, _ = GIFT_CARD
    items.append({"sku": sku, "name": name, "kind": "goods", "purchase_price": price(buy),
                  "sales_price": price(sell), "minimum_stock": each(minimum),
                  "preferred_supplier": {"supplier": CARDS, "lead_time_days": 5}})
    return items


def data():
    return {"partners": PARTNERS, "articles": articles(), "company": COMPANY}


def stock():
    """Opening stock per SKU and the shelf it lies on."""
    rows = {sku: (count, shelf) for sku, *_, count, shelf in BOOKS}
    rows.update({sku: (count, shelf) for sku, *_, count, shelf in STATIONERY})
    rows[GIFT_CARD[0]] = GIFT_CARD[5:7]
    return {sku: value for sku, value in rows.items() if value[0]}


def quotation_id():
    return uuid("quotation", "pickup")


class Bookstore:
    """Classes, shelves, shelved opening stock and one order waiting at the counter."""

    def __init__(self, clients, partner_ids):
        self.master, self.inventory = clients["master"], clients.get("inventory")
        self.sales = clients.get("sales")
        self.partner_ids = partner_ids
        self.counts = {}

    def article(self, sku):
        from urllib.parse import urlencode
        return self.master.call("GET", f"/v1/articles:find-by-sku?{urlencode({'sku': sku})}")[1]

    def set_commercial(self, item):
        """vat_percent and minimum_stock are kept by the generic seed; set them here."""
        article = self.article(item["sku"])
        stored = article.get("commercial") or {}
        wanted = {key: item[key] for key in ("vat_percent", "minimum_stock") if key in item}
        if all(stored.get(key) == value for key, value in wanted.items()):
            return
        facts = {key: stored[key] for key in ("kind", "sales_price", "purchase_price", "preferred_supplier")
                 if key in stored}
        self.master.call("POST", f"/v1/articles/{article['id']}/set-commercial",
                         {"expected_revision": article["revision"], **facts, **wanted})

    def classes(self):
        attributes = {key: uuid("attribute", key) for key in ("isbn", "author", "publisher", "colour", "brand")}
        labels = {"isbn": ("ISBN", "ISBN"), "author": ("Autor", "Author"), "publisher": ("Verlag", "Publisher"),
                  "colour": ("Farbe", "Colour"), "brand": ("Marke", "Brand")}
        for key, attribute in attributes.items():
            german, english = labels[key]
            self.master.call("PUT", f"/v1/classification/attributes/{attribute}", {
                "name": german, "constraint": {"type": "text"},
                "localizations": {"de": {"label": german}, "en": {"label": english}}}, expect=(201, 409))
        book, stationery = uuid("class", "book"), uuid("class", "stationery")
        for class_id, name, english, slots in (
                (book, "Buch", "Book", [("isbn", True), ("author", True), ("publisher", True)]),
                (stationery, "Schreibwaren", "Stationery", [("colour", False), ("brand", False)])):
            self.master.call("PUT", f"/v1/classification/classes/{class_id}/revisions/1", {
                "name": name, "attributes": [{"attribute_id": attributes[key], "required": required}
                                             for key, required in slots],
                "localizations": {"de": {"label": name, "synonyms": []},
                                  "en": {"label": english, "synonyms": []}}}, expect=(201, 409))
        text = lambda key, value: {"attribute_id": attributes[key], "nominal": {"type": "text", "value": value}}
        for sku, _, author, publisher, body, *_ in BOOKS:
            self.assign(sku, book, [text("isbn", isbn(body)), text("author", author), text("publisher", publisher)])
        for sku, _, colour, brand, *_ in STATIONERY:
            values = [text("colour", colour)] if colour else []
            self.assign(sku, stationery, values + [text("brand", brand)])
        self.counts["classes"] = 2

    def assign(self, sku, class_id, values):
        article = self.article(sku)
        self.master.call("PUT", f"/v1/articles/{article['id']}/classification/revisions/1", {
            "class_id": class_id, "class_revision": 1, "values": values}, expect=(201, 409))
        self.counts["classified_articles"] = self.counts.get("classified_articles", 0) + 1

    def shelves(self, warehouse):
        """The shop's shelves as locations of its one warehouse; returns code → location ID."""
        path = f"/v1/inventory/warehouses/{warehouse}/locations"
        _, page = self.inventory.call("GET", f"{path}?limit=50")
        found = {row["code"]: row["id"] for row in page["rows"]}
        revision = page["warehouse_revision"]
        for code, name in SHELVES:
            if code not in found:
                # Under the layout's root, so the root itself is not a shelf.
                _, location = self.inventory.call(
                    "POST", path, {"expected_revision": revision, "code": code, "name": name,
                                   "parent_id": found.get("GENERAL")}, expect=(201,))
                revision = location["warehouse_revision"]
                found[code] = location["id"]
        self.counts["shelves"] = len(SHELVES)
        return found

    def shelve(self, warehouse, shelves):
        """Opening stock from no shelf onto its shelf; a rerun moves nothing again."""
        for sku, (count, shelf) in sorted(stock().items()):
            if shelf:
                self.inventory.call("POST", "/v1/inventory/shelf-moves", {
                    "command_id": uuid("shelve", sku), "warehouse_id": warehouse, "sku": sku,
                    "to_location_id": shelves[shelf], "quantity": each(count)}, expect=(200, 201))
                self.counts["shelved_articles"] = self.counts.get("shelved_articles", 0) + 1

    def pickup_order(self):
        """A customer reserved two books; the order waits at the counter to be handed over."""
        if self.sales is None:
            return
        quotation = quotation_id()
        _, current = self.sales.call("POST", "/v1/sales/quotations", {"id": quotation, "offer": {
            "customer_id": self.partner_ids["K-10001"],
            "lines": [{"sku": "BUCH-1001", "quantity": each(1)}, {"sku": "BUCH-1005", "quantity": each(1)}]}},
            expect=(200, 201))
        path = f"/v1/sales/quotations/{quotation}"
        if current["status"] == "draft":
            valid_until = (datetime.now(timezone.utc) + timedelta(days=7)).isoformat()
            _, current = self.sales.call("POST", f"{path}/issue", {"expected_revision": current["revision"],
                                                                  "valid_until": valid_until})
        if current["status"] == "issued":
            _, current = self.sales.call("POST", f"{path}/accept", {"expected_revision": current["revision"]})
        if current["status"] == "accepted":
            due = (datetime.now(timezone.utc) + timedelta(days=3)).date().isoformat()
            self.sales.call("POST", f"{path}/conversion", {"command_id": uuid("conversion", "pickup"),
                                                           "expected_revision": current["revision"],
                                                           "delivery_date": due}, expect=(200, 201))
        self.counts["orders_waiting_for_pickup"] = 1

    def run(self, data, warehouse):
        for item in data["articles"]:
            self.set_commercial(item)
        self.classes()
        if self.inventory is not None and warehouse:
            self.shelve(warehouse, self.shelves(warehouse))
        self.pickup_order()
        return self.counts

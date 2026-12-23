"""The bookstore demo company (profile `bookstore`): a small bookshop run by two people, the sales
floor and the back room. Everything is invented. It shows that nothing in the services is made for
machines: books and pens are ordinary articles of the kind `goods`; ISBN, author and publisher are
attributes of the article class "Buch", colour and brand those of "Schreibwaren"; a gift card has
none. The shop's one warehouse has shelves (the locations of its layout), and most of the opening
stock lies on them. A wholesaler supplies books and stationery; below its minimum stock an article
is proposed for reordering. Own assembly is switched off, so nothing of manufacturing shows.

With Sales, Inventory and Procurement the shop also gets a short history (`Bookstore.history`), through
the same public APIs and helpers as the machine builders' (demo_history.py): orders handed over from the
shelves and invoiced, purchase orders at the wholesaler in each state, and the wholesaler's invoices.

Loaded by seed_master_data.py --profile bookstore with the same flags as the other profiles."""
from datetime import datetime, timedelta, timezone
from decimal import Decimal
from urllib.parse import urlencode
from uuid import NAMESPACE_URL, uuid5

from demo_history import History, HistoryError, cents, e_invoice, eventually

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
    # A shop sells at fixed prices incl. VAT; what it buys for is net.
    "prices_include_vat": True,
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


# Books: (SKU, title, author, publisher, ISBN body, purchase (net), sales price incl. VAT, minimum, opening stock,
# shelf of the opening stock). Synthetic ISBNs in a range no publisher uses.
BOOKS = [
    ("BUCH-1001", "Der stille Hafen", "Erika Beispiel", "Verlag Lindenblatt", "978-3-00-000101", "13.20", "24", 3, 5, "VR-ROMANE"),
    ("BUCH-1002", "Sommer am Kanal", "Jonas Muster", "Verlag Lindenblatt", "978-3-00-000102", "11.40", "19.90", 2, 1, "VR-ROMANE"),
    ("BUCH-1003", "Die Uhr im Turm", "Petra Probe", "Kranich Verlag", "978-3-00-000103", "14.40", "25", 2, 4, "VR-KRIMI"),
    ("BUCH-1004", "Nebel über Altstadt", "Max Mustermann", "Kranich Verlag", "978-3-00-000104", "10.80", "18", 2, 2, "VR-KRIMI"),
    ("BUCH-1005", "Der kleine Bär und der Mond", "Anna Beispiel", "Wolkenhaus Kinderbuch", "978-3-00-000105", "8.40", "14.90", 3, 6, "VR-KINDER"),
    ("BUCH-1006", "Fünf Freunde im Garten", "Lena Probe", "Wolkenhaus Kinderbuch", "978-3-00-000106", "7.80", "13.90", 2, 3, "VR-KINDER"),
    ("BUCH-1007", "Brot backen für Anfänger", "Tom Beispiel", "Verlag Lindenblatt", "978-3-00-000107", "15.00", "26", 1, 2, "LAGER"),
    ("BUCH-1008", "Wege durch den Schwarzwald", "Clara Muster", "Kranich Verlag", "978-3-00-000108", "16.80", "28", 1, 0, None),
]
# Other goods: (SKU, name, colour, brand, purchase (net), sales price incl. VAT, minimum, stock, shelf); a gift card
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


BOOK_SKUS = {book[0] for book in BOOKS}
# The history: customers' orders handed over from a shelf, invoiced and (partly) paid or still open:
# key → (customer, {SKU: (pieces, shelf)}, how much of the invoice is paid: "all", an amount or None).
SALES = {
    "club": ("K-10006", {"BUCH-1003": (3, "VR-KRIMI")}, "all"),
    "gifts": ("K-10002", {"BUCH-1005": (1, "VR-KINDER"), "BUCH-1006": (1, "VR-KINDER")}, "10"),
    "novel": ("K-10004", {"BUCH-1001": (2, "VR-ROMANE")}, None),
}
# Purchase orders at the wholesaler: key → ({SKU: pieces}, confirmed delivery in days from today or
# None, {SKU: (pieces received, shelf)}). The restock came on time, the late one three days late.
PURCHASES = {
    "restock": ({"BUCH-1001": 4, "BUCH-1003": 3, "BUCH-1005": 4, "SW-2001": 20, "SW-2004": 3}, -19,
                {"BUCH-1001": (4, "VR-ROMANE"), "BUCH-1003": (3, "VR-KRIMI"), "BUCH-1005": (4, "VR-KINDER"),
                 "SW-2001": (20, "LAGER"), "SW-2004": (3, "LAGER")}),
    "late": ({"BUCH-1006": 3, "SW-2002": 2}, -3, {"BUCH-1006": (3, "VR-KINDER"), "SW-2002": (2, "LAGER")}),
    "below-minimum": ({"BUCH-1002": 3, "BUCH-1008": 2}, 3, {}),
    "overdue": ({"BUCH-1004": 3}, -5, {}),
    "partly-received": ({"BUCH-1007": 4}, 1, {"BUCH-1007": (2, "LAGER")}),
}
# Ordered and received that many days ago; the others today.
PURCHASED = {"restock": (23, 19), "late": (12, 0)}
# The wholesaler invoices both received orders: the restock matches and is paid; the late one bills
# a book dearer than ordered and waits to be checked.
SUPPLIER_INVOICES = (("restock", "paid", "cii"), ("late", "deviation", "ubl"))
OFFER = ("K-10005", {"BUCH-1008": 2, "BUCH-1007": 1})


class Bookstore:
    """Classes, shelves, shelved opening stock, a short history and one order waiting at the counter."""

    def __init__(self, clients, partner_ids):
        self.clients = clients
        self.master, self.inventory = clients["master"], clients.get("inventory")
        self.sales, self.procurement = clients.get("sales"), clients.get("procurement")
        self.partner_ids = partner_ids
        self.counts = {}

    def article(self, sku):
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

    def present(self, history):
        """"present", "absent" or "partial" (a run stopped half-way): the club's order comes first,
        the open quotation last."""
        found = lambda key: self.sales.call("GET", f"/v1/sales/quotations/{history.uuid('quotation', key)}",
                                            expect=(200, 404))[0] == 200
        return "present" if found("offer") else "partial" if found("club") else "absent"

    def history(self, data, shelves):
        """A few weeks of the shop: sales from the shelves, purchases at the wholesaler, its invoices.
        Dates the commands take count from today; the services stamp their own times."""
        history = History(self.clients, data, self.partner_ids, profile=PROFILE, language="de")
        state = self.present(history)
        if state == "partial":
            raise HistoryError("the bookstore history stopped half-way earlier; reset the company and load again")
        if state == "present":
            return
        for key, (customer, taken, paid) in SALES.items():
            order = history.order(key, customer, [{"sku": sku, "quantity": each(pieces)}
                                                  for sku, (pieces, _) in taken.items()], 2)
            shipment = self.hand_over(history, order, key, taken, shelves)
            invoice = history.invoice(order, key, [shipment], payment_days=14, percent="7")
            total = invoice["total"]["amount"]
            if paid:
                amount = total if paid == "all" else cents(paid)
                history.pay(invoice, key, amount, 0, f"{history.text['transfer']} {invoice['invoice_number']}")
                history.count("invoices_paid" if paid == "all" else "invoices_partly_paid")
            else:
                history.count("invoices_open")
        received = {}
        for key, (pieces, days, shelved) in PURCHASES.items():
            order = history.issue(history.stated_order(key, WHOLESALER, [
                {"sku": sku, "quantity": each(count)} for sku, count in pieces.items()]), key,
                                  PURCHASED.get(key, (0, 0))[0])
            history.confirm(order, key, days)
            if shelved:
                self.receive(history, order, key, shelved, shelves)
                if all(shelved.get(sku, (0,))[0] == count for sku, count in pieces.items()):
                    received[key] = order
        for index, (key, case, syntax) in enumerate(SUPPLIER_INVOICES):
            self.supplier_invoice(history, received[key], case, syntax, index)
        customer, lines = OFFER
        history.quotation("offer", customer, [{"sku": sku, "quantity": each(pieces)}
                                              for sku, pieces in lines.items()], valid_days=14)
        history.count("quotations_open")
        from demo_functions import Functions
        Functions(history, PROFILE, ("K-10003", "K-10005", "K-10002", "K-10004"),
                  ("BUCH-1001", "BUCH-1005", "BUCH-1003"), WHOLESALER).run()
        self.counts.update(history.counts)

    def hand_over(self, history, order, key, taken, shelves):
        """Hand an order over at the counter from the shelves its copies lie on."""
        by_sku = {line["sku"]: line["id"] for line in order["lines"]}

        def ready():
            # Inventory knows the order once it has reserved for it.
            status, body = self.inventory.call("GET", f"/v1/inventory/sales-orders/{order['id']}/shipments",
                                               expect=(200, 404))
            lines = {line["line_id"]: line for line in body["lines"]} if status == 200 else {}
            return all(by_sku[sku] in lines and int(lines[by_sku[sku]]["ready"]["value"]) >= pieces
                       for sku, (pieces, _) in taken.items())
        eventually(ready, f"copies reserved for order {key}")
        shipment = history.uuid("shipment", key)
        self.inventory.call("POST", f"/v1/inventory/sales-orders/{order['id']}/shipments", {
            "command_id": shipment, "lines": [
                {"line_id": by_sku[sku], "quantity": each(pieces), "location_id": shelves[shelf]}
                for sku, (pieces, shelf) in taken.items()]}, expect=(201,))
        history.count("shipments")
        return shipment

    def receive(self, history, order, key, shelved, shelves):
        """Goods received from the wholesaler straight onto shelves."""
        path = f"/v1/inventory/purchase-orders/{order['purchase_order_id']}/receipts"
        eventually(lambda: self.inventory.call("GET", path, expect=(200, 404))[0] == 200,
                   f"purchase order {key} in Inventory")
        self.inventory.call("POST", path, {
            "command_id": history.uuid("receipt", key),
            "received_on": history.day(-PURCHASED.get(key, (0, 0))[1]), "lines": [
            {"line_id": line["line_id"], "quantity": each(shelved[line["sku"]][0]),
             "location_id": shelves[shelved[line["sku"]][1]]}
            for line in order["lines"] if line["sku"] in shelved]}, expect=(201,))
        history.count("goods_receipts")

    def supplier_invoice(self, history, purchase, case, syntax, index):
        """The wholesaler's e-invoice for a received order: books at 7 %, stationery at 19 % VAT."""
        order = eventually(lambda: (lambda current: current if current["state"] == "received" else None)(
            history.purchase_order(purchase["purchase_order_id"])), f"goods receipt of {case} in Procurement")
        lines = [(line["sku"], line["name"], line["quantity"]["value"],
                  cents(Decimal(line["unit_price"]["amount"]) * Decimal("1.05") + Decimal("0.01"))
                  if case == "deviation" and n == 0 else line["unit_price"]["amount"],
                  line["unit_price"]["per"]["value"], "7" if line["sku"] in BOOK_SKUS else "19")
                 for n, line in enumerate(order["lines"])]
        number = f"GH-{history.today.year}-{10417 + index}"
        data = e_invoice(syntax, number, history.day(0), history.day(30), order["supplier"]["name"],
                         order["purchase_order_number"], lines)
        _, invoice = self.procurement.call(
            "POST", f"/v1/procurement/supplier-invoices?{urlencode({'file_name': f'{number}.xml'})}", data,
            expect=(200, 201), content_type="application/xml")
        history.count("supplier_invoices")
        if case == "paid":
            path = f"/v1/procurement/supplier-invoices/{invoice['id']}"
            _, invoice = self.procurement.call("POST", f"{path}/approval", {
                "expected_revision": invoice["revision"], "reason": history.text["approve"]})
            self.procurement.call("POST", f"{path}/payment", {
                "expected_revision": invoice["revision"], "paid_on": history.day(0)})

    def no_assembly(self):
        """Switched off by hand, as a trader would: only then the Workspace hides manufacturing."""
        if "manufacturing" not in self.clients:
            return
        path = "/v1/manufacturing/settings"
        _, saved = self.clients["manufacturing"].call("GET", path)
        if saved["revision"] == 0:
            self.clients["manufacturing"].call("PUT", path, {"expected_revision": 0, "assembly": False})

    def run(self, data, warehouse):
        for item in data["articles"]:
            self.set_commercial(item)
        self.classes()
        self.no_assembly()
        if self.inventory is not None and warehouse:
            shelves = self.shelves(warehouse)
            self.shelve(warehouse, shelves)
            if self.sales is not None and self.procurement is not None:
                self.history(data, shelves)
        # Last: the seed counts the company as loaded once this order is.
        self.pickup_order()
        return self.counts

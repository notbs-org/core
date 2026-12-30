"""Something to try for every newer function, in each demo company, through the public APIs.

An article bought in cartons of twelve, a flat-rate service, sales texts, quotations with formatted
line texts and a free line, an order without a quotation, files waiting in the document inbox, kanban
points in every state, look-alike articles and partners, a machine with only a draft bill of materials,
machine groups with orders for parts made to drawing, and a calculation in each status with its own margin, one of them without a customer. demo_history.py runs this for the machine builders,
bookstore.py for the shop. Everything is invented and the same on every run; dates count from today.
"""
from datetime import datetime, timedelta, timezone
from decimal import ROUND_HALF_UP, Decimal
from uuid import NAMESPACE_URL, uuid5

# Calculations: status → subject and packages (title, material in EUR, hours of the first and the
# second service).
TEXTS = {
    "de": {
        "carton": ("PRT-3906", "Fettkartusche 400 g", "5.4", "8.9"),
        "flat": ("SRV-5009", "Anfahrtspauschale", "120", "180"),
        "flat_text": "An- und Abreise eines Monteurs bis 150 km, **einschließlich Fahrzeug**.",
        "goods_text": "**Komplett montiert und geprüft.**\n\n- Aufstellung und Abnahme bei Ihnen\n"
                      "- Betriebsanleitung und CE-Erklärung\n- 24 Monate Gewährleistung",
        "line_text": "*Lieferung frei Haus.* Enthalten sind:\n\n- Aufbau und Verdrahtung\n- Abnahme mit Ihren Teilen",
        "offer": ("Prüfzelle mit Anpassung", "Anpassung an Ihre Fördertechnik", "2400",
                  "Wir passen Höhe und Übergabe an:\n\n1. Aufmaß vor Ort\n2. Übergabeblech nach Maß\n3. Probelauf"),
        "draft": ("Ersatzteile und Wartung", "Wartung nach Aufwand", "650",
                  "Einmal im Jahr: **Sichtprüfung, Schmierung, Protokoll.**"),
        "inbox": (("Anfrage Falkenmuster Anlagenbau GmbH", "anfrage-falkenmuster.pdf",
                   ["Falkenmuster Anlagenbau GmbH", "Musterallee 8", "12345 Beispielstadt",
                    "Bitte senden Sie uns ein Angebot für folgende Teile:", "4 x {first}", "2 x {second}",
                    "Synthetisches Demo-Dokument"]),
                  ("Preisliste Schmierstoffe", "preisliste-schmierstoffe.pdf",
                   ["Fettkartusche 400 g, Karton mit 12 Stück", "Preise je Karton, gültig bis Jahresende",
                    "Synthetisches Demo-Dokument"]),
                  ("Lieferschein ohne Bestellnummer", "lieferschein-unklar.pdf",
                   ["Zwei Pakete, angenommen vom Lager", "Bestellnummer fehlt, bitte zuordnen",
                    "Synthetisches Demo-Dokument"])),
        "places": (("MP-01", "Montageplatz 1"), ("MP-02", "Montageplatz 2")),
        "kanban": (("PRT-3907", "Sechskantmutter M8, verzinkt", "0.04", "0.09"),
                   ("PRT-3908", "Kabelbinder 200 mm, schwarz", "0.03", "0.07"),
                   ("PRT-3909", "Aderendhülse 1,5 mm² mit Kragen", "0.02", "0.05")),
        "opening": "Anfangsbestand",
        "machines": {"milling": "Fräsen 5-Achs", "turning": "Drehen", "assembly": "Montage",
                     "commissioning": "Inbetriebnahme"},
        "maintenance": "Wartung",
        "outside": "Härten beim Dienstleister",
        "parts": {
            "housings": ("Gehäuse nach Zeichnung, 20 Stück", "2400", (("milling", 96), ("turning", 24))),
            "shafts": ("Wellen und Flansche", "1650", (("turning", 24), ("milling", 60))),
            "brackets": ("Halterungen für eine Förderstrecke", "1900", (("milling", 70), ("turning", 30))),
        },
        "drafted": "Etikettierstation ES 20",
        "built_in": "Vormontiert",
        "contacts": (("Miriam Beispiel", "Technische Leitung", "technik@example.com", "+49 711 000000-12"),
                     ("Jonas Muster", "Buchhaltung", "buchhaltung@example.com", None)),
        "talks": ("Am Telefon: Die neue Halle wird im Frühjahr fertig, dann soll eine zweite Anlage dazukommen.",
                  "Budget für die zweite Anlage wird gerade geprüft. Nachfragen, ob es freigegeben ist."),
        "worked": ("Vormontage", "Verdrahtung", "Inbetriebnahme im Haus"),
        "material": "Material für {package}",
        "calculations": {
            "offered": ("Teilezuführung für eine Presse",
                        [("Zuführung", "5200", 40, 16), ("Steuerung", "2900", 36, 20)]),
            "accepted": ("Umbau einer Verpackungslinie",
                         [("Umbau", "8800", 90, 24), ("Neue Greifer", "3100", 28, 8)]),
            "declined": ("Schutzhaube mit Absaugung", [("Schutzhaube", "4600", 30, 6)]),
            "expired": ("Nachrüstung Bildverarbeitung", [("Kamera und Halter", "7400", 20, 30)]),
            "in_work": ("Palettierer, Richtpreis nach Stückliste", [("Palettierer", "MCH-1902/v1.0", 60, 24)]),
        },
    },
    "en": {
        "carton": ("PRT-3906", "Grease cartridge 400 g", "5.4", "8.9"),
        "flat": ("SRV-5009", "Travel flat rate", "120", "180"),
        "flat_text": "Travel of one fitter up to 150 km, **including the vehicle**.",
        "goods_text": "**Assembled and tested.**\n\n- Set up and accepted at your site\n"
                      "- Operating manual and CE declaration\n- 24 months warranty",
        "line_text": "*Delivered free of charge.* It includes:\n\n- Assembly and wiring\n- Acceptance with your parts",
        "offer": ("Test cell with adaptation", "Adaptation to your conveyors", "2400",
                  "We adapt height and transfer:\n\n1. Measuring on site\n2. Transfer plate made to measure\n"
                  "3. Trial run"),
        "draft": ("Spare parts and maintenance", "Maintenance by effort", "650",
                  "Once a year: **visual check, lubrication, report.**"),
        "inbox": (("Inquiry Falconsample Plants Ltd", "inquiry-falconsample.pdf",
                   ["Falconsample Plants Ltd", "Sample Road 8", "12345 Exampletown",
                    "Please send us a quotation for these parts:", "4 x {first}", "2 x {second}",
                    "Synthetic demo document"]),
                  ("Price list lubricants", "price-list-lubricants.pdf",
                   ["Grease cartridge 400 g, carton of 12", "Prices per carton, valid until the end of the year",
                    "Synthetic demo document"]),
                  ("Delivery note without order number", "delivery-note-unclear.pdf",
                   ["Two parcels, accepted by the warehouse", "Order number missing, please assign",
                    "Synthetic demo document"])),
        "places": (("MP-01", "Assembly station 1"), ("MP-02", "Assembly station 2")),
        "kanban": (("PRT-3907", "Hexagon nut M8, galvanized", "0.04", "0.09"),
                   ("PRT-3908", "Cable tie 200 mm, black", "0.03", "0.07"),
                   ("PRT-3909", "Wire ferrule 1.5 mm² with collar", "0.02", "0.05")),
        "opening": "Opening stock",
        "machines": {"milling": "5-axis milling", "turning": "Turning", "assembly": "Assembly",
                     "commissioning": "Commissioning"},
        "maintenance": "Maintenance",
        "outside": "Hardening by a supplier",
        "parts": {
            "housings": ("Housings to drawing, 20 pieces", "2400", (("milling", 96), ("turning", 24))),
            "shafts": ("Shafts and flanges", "1650", (("turning", 24), ("milling", 60))),
            "brackets": ("Brackets for a conveyor line", "1900", (("milling", 70), ("turning", 30))),
        },
        "drafted": "Labelling station LS 20",
        "built_in": "Built beforehand",
        "contacts": (("Miriam Sample", "Engineering", "engineering@example.com", "+49 711 000000-12"),
                     ("Jonas Sample", "Accounts", "accounts@example.com", None)),
        "talks": ("On the phone: the new hall is ready in spring, then they want a second machine.",
                  "The budget for the second machine is under review. Ask whether it is approved."),
        "worked": ("Pre-assembly", "Wiring", "Start-up in the workshop"),
        "material": "Material for {package}",
        "calculations": {
            "offered": ("Part feeder for a press", [("Feeder", "5200", 40, 16), ("Controls", "2900", 36, 20)]),
            "accepted": ("Conversion of a packaging line",
                         [("Conversion", "8800", 90, 24), ("New grippers", "3100", 28, 8)]),
            "declined": ("Safety hood with extraction", [("Safety hood", "4600", 30, 6)]),
            "expired": ("Vision retrofit", [("Camera and bracket", "7400", 20, 30)]),
            "in_work": ("Palletizer, guide price from the BOM", [("Palletizer", "MCH-1902/v1.0", 60, 24)]),
        },
    },
    "bookstore": {
        "carton": ("SW-2003", None, None, None),
        "flat": ("DL-4001", "Geschenkverpackung", "0.8", "2.5"),
        "flat_text": "Papier nach Wahl, **Schleife und Grußkarte** inbegriffen.",
        "goods_text": "**Neu im Programm.** Ein ruhiger Roman über einen Hafen im Winter.\n\n"
                      "- Gebunden, mit Lesebändchen\n- Auf Wunsch signiert",
        "line_text": "*Auf Wunsch als Geschenk verpackt.*",
        "offer": ("Büchertisch für das Schulfest", "Büchertisch mit Betreuung", "90",
                  "Wir bringen den Tisch mit:\n\n1. Aufbau ab 13 Uhr\n2. Beratung und Verkauf\n3. Abbau"),
        "draft": ("Lesekreis im Frühjahr", "Raum für den Leseabend", "45", "Zwei Stunden, **mit Getränken**."),
        "inbox": (("Anfrage Grundschule am Musterbach gGmbH", "anfrage-grundschule.pdf",
                   ["Grundschule am Musterbach gGmbH", "Bachweg 5", "79100 Freiburg",
                    "Bitte senden Sie uns ein Angebot für folgende Artikel:", "20 x {first}", "10 x {second}",
                    "Synthetisches Demo-Dokument"]),
                  ("Verlagsvorschau Frühjahr", "verlagsvorschau.pdf",
                   ["Neuerscheinungen im Frühjahr", "Synthetisches Demo-Dokument"])),
        "places": (("VR-PACKTISCH", "Verkaufsraum · Packtisch"),),
        "contacts": (("Miriam Beispiel", "Schulbibliothek", "bibliothek@example.com", "+49 761 000000-12"),),
        "talks": ("Möchte im Frühjahr wieder einen Büchertisch, diesmal mit mehr Bilderbüchern.",
                  "Wegen der Klassensätze nachfragen."),
        "kanban": (("SW-2101", "Papiertragetasche, mittel", "0.18", "0.4"),
                   ("SW-2102", "Geschenkband, Rolle 10 m", "0.95", "2.2")),
        "opening": "Anfangsbestand",
        "material": "Bücher und Material für {package}",
        "calculations": {
            "offered": ("Büchertisch Stadtfest", [("Stand und Betreuung", "180", None, None)]),
            "accepted": ("Lesung mit Bewirtung", [("Abend", "320", None, None)]),
            "declined": ("Bücherkisten für Schulen", [("Zehn Kisten", "640", None, None)]),
            "expired": ("Adventskalender mit Büchern", [("Kalender", "410", None, None)]),
            "in_work": ("Lesereihe im Sommer, erste Schätzung", [("Vier Abende", "900", None, None)]),
        },
    },
}
# Hours on orders of the machine builder: order, days ago, minutes.
WORKED = (("partly-shipped", 6, 210), ("partly-shipped", 5, 465), ("received", 5, 45), ("partly-shipped", 4, 180),
          ("received", 3, 390), ("waiting", 2, 90), ("received", 1, 315), ("at-risk", 1, 75),
          ("project", 12, 480), ("project", 11, 450), ("project", 9, 480), ("project", 8, 420), ("project", 7, 510))
# The machine groups: how many machines, and the usable hours of one from Monday to Friday.
MACHINES = {"milling": (1, "8"), "turning": (1, "7.5"), "assembly": (3, "7.5"), "commissioning": (1, "7.5")}
# When the orders for parts are due, in days; the third one is still a quotation.
PARTS_DUE = {"housings": 40, "shafts": 28, "brackets": 45}
# A person's own days: the orders and minutes of each working day, today's first.
OWN_DAYS = ((("partly-shipped", 90),), (("received", 240), ("at-risk", 210)), (("partly-shipped", 450),),
            (("waiting", 120), ("partly-shipped", 330)), (("received", 435),), (("at-risk", 180), ("waiting", 285)))
# A company without these orders: the one its people work on, so that the calculated project keeps its hours.
OWN_ORDER = {"it-services": "consulting"}
# Material markup and reserve in percent, so every calculation has its own margin.
MARKUPS = {"offered": ("18", "5"), "accepted": ("30", "5"), "declined": ("8", "0"), "expired": ("12", "3"),
           "in_work": ("25", "10")}
# Kanban keeps its containers by material revision.
REVISION = "A"
CARTON, FLAT = "CASE", "LS"


def each(value):
    return {"value": str(value), "unit": "EA"}


def eur(amount, unit="EA"):
    return {"amount": amount, "currency": "EUR", "per": {"value": "1", "unit": unit}}


def no_assembly(clients):
    """Switched off by hand, as a trader would: only then the Workspace hides manufacturing."""
    if "manufacturing" not in clients:
        return
    path = "/v1/manufacturing/settings"
    _, saved = clients["manufacturing"].call("GET", path)
    if saved["revision"] == 0:
        clients["manufacturing"].call("PUT", path, {"expected_revision": 0, "assembly": False})


def own_week(registry, profile, person, today):
    """Working time of the last days that one person records for themselves. `registry` acts as that
    person; false where the company records none or the person may not."""
    status, used = registry.call("GET", "/v1/registry/functions", expect=(200, 403, 404))
    if status != 200 or not used["working_time"]:
        return False
    days = [day for day in (today - timedelta(days=ago) for ago in range(8)) if day.weekday() < 5]
    # At a weekend there is no work today.
    planned = OWN_DAYS if today.weekday() < 5 else OWN_DAYS[1:]
    seed = f"https://notbs.org/seed/{profile}/history"
    record = lambda order: str(uuid5(NAMESPACE_URL, f"{seed}/order/{OWN_ORDER.get(profile, order)}"))
    for day, rows in zip(days, planned):
        for order, minutes in rows:
            status, _ = registry.call("POST", "/v1/workspace/working-time", {
                "id": str(uuid5(NAMESPACE_URL, f"{seed}/own-time/{person}/{day}/{order}")),
                "day": day.isoformat(), "minutes": minutes,
                "subject": {"kind": "sales_order", "id": record(order)}},
                expect=(200, 201, 403))
            if status == 403:
                return False
    return True


class Functions:
    """`history` is the company's demo_history.History, `customers` four of its EUR customers, `goods`
    the main article and two articles in stock, `services` two services sold by the hour."""

    def __init__(self, history, company, customers, goods, supplier, services=()):
        self.history, self.text, self.shop = history, TEXTS[company], company == "bookstore"
        self.master, self.sales, self.inventory = history.master, history.sales, history.inventory
        self.customers = [history.ids[code] for code in customers]
        self.original, self.goods, self.services = customers[0], goods, services
        self.supplier = history.ids[supplier]
        self.warehouse = self.inventory.call("GET", "/v1/inventory/warehouses?limit=1")[1]["rows"][0]["id"]
        self.path = f"/v1/inventory/warehouses/{self.warehouse}"

    def uuid(self, kind, key):
        return self.history.uuid(f"function-{kind}", key)

    def count(self, key, by=1):
        self.history.count(key, by)

    # -- articles --------------------------------------------------------------------------------
    def article(self, sku, name):
        self.master.call("POST", "/v1/articles:register", {"sku": sku, "name": name}, expect=(201, 409))
        return self.history.article(sku)

    def commercial(self, sku, name, kind, purchase, sales, **facts):
        article = self.article(sku, name)
        self.master.call("POST", f"/v1/articles/{article['id']}/set-commercial", {
            "expected_revision": article["revision"], "kind": kind, "purchase_price": purchase,
            "sales_price": sales, **facts})

    def flat_rate(self):
        """A service sold as a flat rate instead of by the hour."""
        self.master.call("POST", "/v1/units:register", {"code": FLAT}, expect=(201, 409))
        sku, name, cost, sales = self.text["flat"]
        article = self.article(sku, name)
        self.master.call("POST", f"/v1/articles/{article['id']}/unit-roles", {
            "expected_revision": 0, "stock": {"unit": FLAT, "increment": "1"}}, expect=(201,))
        self.commercial(sku, name, "service", eur(cost, FLAT), eur(sales, FLAT))
        self.count("flat_rate_services")

    def cartons(self):
        """Kept and sold by the piece, bought in cartons: 1 carton is 12 pieces. The article is below
        its minimum stock, so the reorder proposal shows whole cartons."""
        self.master.call("POST", "/v1/units:register", {"code": CARTON}, expect=(201, 409))
        sku, name, cost, sales = self.text["carton"]
        if name:
            self.commercial(sku, name, "bought_in_part", eur(cost), eur(sales), minimum_stock=each(24),
                            preferred_supplier={"partner_id": self.supplier, "lead_time_days": 4})
            self.stock([(sku, 5, "")])
        roles = f"/v1/articles/{self.history.article(sku)['id']}"
        _, rule = self.master.call("POST", f"{roles}/purchase-pack-rule", {
            "expected_revision": 0, "purchase_unit": CARTON, "purchase_scale": 0,
            "stock_per_purchase": {"unit": "EA", "value": "12"}, "stock_scale": 0}, expect=(201,))
        self.master.call("POST", f"{roles}/unit-roles", {
            "expected_revision": 0, "stock": {"unit": "EA", "increment": "1"},
            "purchase": {"pack_rule_revision": rule["revision"], "increment": "1"}}, expect=(201,))
        self.count("articles_in_cartons")

    def sales_texts(self):
        for sku, text in ((self.goods[0], self.text["goods_text"]), (self.text["flat"][0], self.text["flat_text"])):
            article = self.history.article(sku)
            self.master.call("PUT", f"/v1/articles/{article['id']}/sales-text",
                             {"expected_revision": article["revision"], "text": text})
            self.count("sales_texts")

    def look_alikes(self):
        """An article and a customer entered twice, the second time in capitals."""
        shouted = lambda name: "".join(letter if letter == "ß" else letter.upper() for letter in name)
        article = self.history.articles[self.goods[1]]
        self.commercial(f"{self.goods[1]}-2", shouted(article["name"]), article["kind"],
                        article["purchase_price"], article["sales_price"])
        partner = next(p for p in self.history.data["partners"] if p["code"] == self.original)
        self.master.call("POST", "/v1/partners:register", {
            "code": f"{partner['code']}-2", "name": shouted(partner["name"]), "roles": ["customer"],
            "profile": partner["profile"]}, expect=(201,))
        self.count("look_alikes", 2)

    # -- warehouse -------------------------------------------------------------------------------
    def talks(self):
        """A customer with more than one contact person, and what was said on the phone."""
        customer = self.customers[1]
        path = f"/v1/partners/{customer}"
        partner = self.master.call("GET", path)[1]
        known = partner.get("contacts", [])
        people = [{key: value for key, value in zip(("name", "role", "email", "phone"), person) if value}
                  for person in self.text["contacts"]]
        self.master.call("POST", f"{path}/set-contacts", {
            "expected_revision": partner["revision"], "contacts": known + people}, expect=(204,))
        self.count("contacts", len(people))
        if self.history.registry is None:
            return
        for index, text in enumerate(self.text["talks"]):
            remind = {"remind_on": self.history.day(index * 7)} if index else {}
            self.history.registry.call("POST", f"/v1/workspace/partners/{customer}/notes", {
                "id": self.uuid("note", str(index)), "text": text, **remind}, expect=(200, 201))
            self.count("notes")

    def stock(self, rows):
        """(SKU, quantity, material revision or "", unit if not pieces) as opening stock."""
        lines = ["sku,quantity,product_revision,unit,reason",
                 *(f"{sku},{quantity},{revision},{unit[0] if unit else 'EA'},{self.text['opening']}"
                   for sku, quantity, revision, *unit in rows)]
        _, checked = self.inventory.call("POST", "/v1/inventory/stock-imports", "\n".join(lines).encode() + b"\n",
                                         expect=(201,), content_type="text/csv")
        self.inventory.call("POST", f"/v1/inventory/stock-imports/{checked['id']}/apply")

    def measured_parts(self):
        """Cable in metres and grease in kilograms, for the assemblies that take them."""
        self.stock([("PRT-3901", "237.5", "", "M"), ("PRT-3904", "8.8", "", "KG")])
        self.count("measured_parts_in_stock", 2)

    def kanban(self):
        """Containers refilled from the shelf: one refilled, one reported empty; at the machine
        builders also one reported empty at a point that is switched off, and one still full."""
        parts = self.text["kanban"]
        for sku, name, cost, sales in parts:
            self.commercial(sku, name, "goods" if self.shop else "bought_in_part", eur(cost), eur(sales),
                            preferred_supplier={"partner_id": self.supplier, "lead_time_days": 5})
        self.stock([(sku, 600, REVISION) for sku, *_ in parts])
        _, page = self.inventory.call("GET", f"{self.path}/locations?limit=50")
        revision, bins = page["warehouse_revision"], {row["code"]: row["id"] for row in page["rows"]}
        for code, name in self.text["places"]:
            _, place = self.inventory.call("POST", f"{self.path}/locations", {
                "expected_revision": revision, "code": code, "name": name,
                **({"parent_id": bins["GENERAL"]} if self.shop and "GENERAL" in bins else {})}, expect=(201,))
            revision, bins[code] = place["warehouse_revision"], place["id"]
        shelf = bins["LAGER" if self.shop else "B-01"]
        for sku, *_ in parts:
            self.inventory.call("POST", "/v1/inventory/shelf-moves", {
                "command_id": self.uuid("placement", sku), "warehouse_id": self.warehouse,
                "to_location_id": shelf, "sku": sku, "product_revision": REVISION,
                "quantity": each(400)}, expect=(201,))

        def snapshot(sku, location):
            query = f"location_id={location}&sku={sku}&revision={REVISION}"
            _, found = self.inventory.call("GET", f"{self.path}/stock?{query}")
            return found.get("count_snapshot") or {"warehouse_revision": revision, "stock_revision": 0}
        places = [bins[code] for code, _ in self.text["places"]]
        for index, state in enumerate(("refilled", "empty") if self.shop else ("refilled", "empty", "paused", "full")):
            sku, place = parts[index % len(parts)][0], places[index // 2 % len(places)]
            point, request = self.uuid("kanban-point", state), self.uuid("kanban-request", state)
            terms = {"source": {"warehouse_id": self.warehouse, "location_id": shelf},
                     "destination": {"warehouse_id": self.warehouse, "location_id": place},
                     "sku": sku, "revision": REVISION, "unit": "EA", "container_quantity": "100"}
            path = f"/v1/inventory/kanban/replenishment-points/{point}"
            self.inventory.call("PUT", path, {"expected_revision": 0, "active": True, "terms": terms}, expect=(201,))
            self.count("kanban_points")
            if state != "full":
                self.inventory.call("POST", "/v1/inventory/kanban/requests", {
                    "request_id": request, "point_id": point, "expected_point_revision": 1}, expect=(201,))
            if state == "refilled":
                self.inventory.call("PUT", f"/v1/inventory/kanban/requests/{request}/fulfillment", {
                    "source_snapshot": snapshot(sku, shelf), "destination_snapshot": snapshot(sku, place)},
                    expect=(201,))
            if state == "paused":
                self.inventory.call("PUT", path, {"expected_revision": 1, "active": False, "terms": terms})

    # -- sales -----------------------------------------------------------------------------------
    def issue(self, quotation_id, revision, valid):
        until = datetime.now(timezone.utc) + valid
        return self.sales.call("POST", f"/v1/sales/quotations/{quotation_id}/issue",
                               {"expected_revision": revision, "valid_until": until.isoformat()})[1]

    def quotations(self):
        """An issued quotation and a draft, each with formatted texts and a line without an article."""
        flat = {"value": "1", "unit": FLAT}
        for key, customer, sku in (("offer", self.customers[1], self.goods[0]),
                                   ("draft", self.customers[2], self.goods[2])):
            subject, title, amount, text = self.text[key]
            _, draft = self.sales.call("POST", "/v1/sales/quotations", {"id": self.uuid("quotation", key), "offer": {
                "customer_id": customer, "subject": subject, "lines": [
                    {"sku": sku, "quantity": each(1), "text": self.text["line_text"]},
                    {"title": title, "quantity": flat, "unit_price": eur(amount, FLAT), "text": text},
                    {"sku": self.text["flat"][0], "quantity": flat, "text": self.text["flat_text"]}]}}, expect=(201,))
            if key == "offer":
                self.issue(draft["id"], draft["revision"], timedelta(days=28))
                self.count("quotations_open")
            self.count("quotations")
            self.count("quotations_with_free_lines")

    def direct_order(self):
        """Ordered by phone: goods from the shelf and a flat rate still to do, without a quotation."""
        order_id = self.uuid("order", "direct")
        _, order = self.sales.call("POST", "/v1/sales/orders", {"id": order_id, "offer": {
            "customer_id": self.customers[3], "delivery_date": self.history.day(5), "lines": [
                {"sku": self.goods[1], "quantity": each(1)},
                {"sku": self.text["flat"][0], "quantity": {"value": "1", "unit": FLAT}}]}}, expect=(201,))
        self.sales.call("POST", f"/v1/sales/orders/{order_id}/confirmation", {
            "command_id": self.uuid("confirmation", "direct"), "expected_revision": order["revision"]})
        self.count("orders_without_quotation")

    def costs(self, key, title, material, hours):
        cost = lambda name, **facts: {"id": self.uuid("cost", f"{key}-{title}-{name}"), **facts}
        if "/" in material:
            sku, bom = material.split("/")
            found = [cost("bom", kind="material", sku=sku, bom_revision=bom, quantity=each(1))]
        else:
            found = [cost("material", kind="material", title=self.text["material"].format(package=title),
                          quantity=each(1), cost_rate=eur(material))]
        return found + [cost(sku, kind="labour", sku=sku, quantity={"value": str(value), "unit": "H"})
                        for sku, value in zip(self.services, hours) if value]

    @staticmethod
    def with_vat(net):
        """A net price at the standard rate, in whole euros, as a shop asks it."""
        return str((Decimal(net) * Decimal("1.19")).quantize(Decimal(1), ROUND_HALF_UP))

    def calculations(self):
        """One calculation in each status; the one in work has no customer yet."""
        for index, (key, (subject, packages)) in enumerate(self.text["calculations"].items()):
            if any("/" in material for _, material, *_ in packages) and self.history.manufacturing is None:
                continue
            markup, reserve = MARKUPS[key]
            quotation_id = self.uuid("calculation", key)
            path = f"/v1/sales/quotations/{quotation_id}"
            _, quotation = self.sales.call("POST", "/v1/sales/calculations", {
                "quotation_id": quotation_id, "subject": subject,
                **({} if key == "in_work" else {"customer_id": self.customers[index % len(self.customers)]}),
                "calculation": {
                    "settings": {"material_markup_percent": markup, "reserve_percent": reserve,
                                 "rounding_step": {"amount": "10.00", "currency": "EUR"}},
                    "packages": [{"id": self.uuid("package", f"{key}-{title}"), "title": title,
                                  "costs": self.costs(key, title, material, hours)}
                                 for title, material, *hours in packages]}}, expect=(201,))
            self.count("calculations")
            if key == "in_work":
                continue
            _, saved = self.sales.call("GET", f"{path}/calculation")
            if self.shop:
                # A calculation is net: the shop enters its prices incl. VAT itself.
                _, offered = self.sales.call("PUT", path, {
                    "expected_revision": quotation["revision"], "offer": {
                        "customer_id": self.customers[index % len(self.customers)], "subject": subject,
                        "lines": [{"title": package["title"], "quantity": {"value": "1", "unit": FLAT},
                                   "unit_price": eur(self.with_vat(package["figures"]["price"]["amount"]), FLAT)}
                                  for package in saved["packages"]]}})
            else:
                _, offered = self.sales.call("POST", f"{path}/calculation/offer", {
                    "expected_revision": saved["revision"], "expected_quotation_revision": quotation["revision"]})
            if key == "offered":
                continue
            # Nothing can be back-dated: the offer a customer lets pass is valid through today only.
            issued = self.issue(quotation_id, offered["revision"],
                                timedelta(seconds=30) if key == "expired" else timedelta(days=21))
            self.count("quotations")
            if key != "expired":
                self.sales.call("POST", f"{path}/{'accept' if key == 'accepted' else 'decline'}",
                                {"expected_revision": issued["revision"]})

    # -- bills of materials ----------------------------------------------------------------------
    def drafted_machine(self):
        """A machine that has only a draft bill of materials: just the people who edit them see it."""
        part = self.history.article(self.goods[2])
        self.history.manufacturing.call("POST", "/v1/manufacturing/boms:import", {
            "sku": "MCH-1950", "name": self.text["drafted"], "components": [
                {"sku": "BG-4003", "name": self.history.article("BG-4003")["name"],
                 "quantity": "1", "unit": "EA"},
                {"sku": part["sku"], "name": part["name"], "quantity": "2", "unit": "EA"}]}, expect=(201,))
        self.count("machines_only_drafted")

    def product_files(self):
        """A machine being built: its product file has started, the two drive units it needs were built
        beforehand with files of their own. One of them is in the machine, the other still to go in."""
        from demo_history import eventually
        history, year = self.history, self.history.today.year
        drive_unit, inside, screws = "BG-4002", ("BG-4005", "BG-4006"), "PRT-3905"
        for sku in (drive_unit, *inside):
            history.set_commercial(sku, serial_numbered=True)
        history.set_commercial(screws, lot_tracked=True)
        order = history.order("in-assembly", self.original, [{"sku": self.goods[0], "quantity": each(1)}], 28)
        history.availability(order)
        orders = "/v1/manufacturing/assembly-orders"

        def build(key, line, pieces):
            return history.manufacturing.call("POST", orders, {
                "id": self.uuid("assembly", key), "sales_order_id": order["id"], "line_id": line,
                "quantity": each(pieces)}, expect=(201,))[1]["id"]
        machine = build("machine", order["lines"][0]["id"], 1)
        needed = {}

        def reserved():
            lines = self.inventory.call("GET", f"/v1/inventory/sales-orders/{order['id']}/stock-coverage")[1]["lines"]
            needed.update({line["sku"]: line["line_id"] for line in lines
                           if line.get("assembly_order_id") == machine})
            return drive_unit in needed
        eventually(reserved, "the components of the machine")
        drives = build("drives", needed[drive_unit], 2)
        history.manufacturing.call("POST", f"{orders}/{drives}/completions", {
            "command_id": self.uuid("completion", "drives"), "quantity": each(2), "parts_later": True}, expect=(201,))
        started = self.uuid("instance", "machine")
        self.inventory.call("POST", f"/v1/inventory/assembly-orders/{machine}/units", {"instance_id": started},
                            expect=(201,))
        items = self.inventory.call("GET", f"/v1/inventory/instances/{started}/parts-to-record")[1]["items"]
        asked = {item["sku"]: item for item in items}

        def record(unit, key, installed):
            self.inventory.call("POST", f"/v1/inventory/instances/{unit}/changes", {
                "command_id": self.uuid("built-in", key), "expected_revision": 0, "kind": "assembly",
                "reason": self.text["built_in"], "installed": installed}, expect=(201,))
        units = asked[drive_unit]["units"][:2]
        for index, unit in enumerate(units):
            record(unit["instance_id"], f"drive-{index}", [
                history.part(sku, f"{prefix}-{year}-{number + index}")
                for sku, prefix, number in zip(inside, ("AM", "GE"), (310, 1180))])
        record(started, "machine", [
            {"article_id": asked[drive_unit]["article_id"], "version_id": units[0]["version_id"],
             "quantity": each(1), "instance_id": units[0]["instance_id"]},
            {"article_id": asked[screws]["article_id"], "version_id": asked[screws]["version_id"],
             "quantity": asked[screws]["quantity"], "lot": f"L-{year}-117"}])
        self.count("product_files_in_assembly", 3)

    # -- documents -------------------------------------------------------------------------------
    def inbox(self):
        """Files nobody filed yet; the inquiry comes from a company that is no customer."""
        from demo_history import pdf
        for index, (title, name, lines) in enumerate(self.text["inbox"]):
            lines = [line.format(first=self.goods[1], second=self.goods[2]) for line in lines]
            self.history.upload(f"inbox-{index}", title, name, pdf(lines[0], lines[1:]), [])
            self.count("documents_in_inbox")

    # -- the machines ----------------------------------------------------------------------------
    def production(self):
        """Machine groups, two orders for parts made to drawing and a quotation for a third, so the
        workload shows a week that is too full and what the quotation would add to it."""
        manufacturing, path = self.history.manufacturing, "/v1/manufacturing/machine-groups"
        status, plant = manufacturing.call("GET", path, expect=(200, 403, 404))
        if status != 200 or plant["revision"]:
            return
        words, ids = self.text["machines"], {key: self.uuid("machine-group", key) for key in MACHINES}
        services = dict(zip(("assembly", "commissioning"), self.services))
        manufacturing.call("PUT", path, {"expected_revision": 0, "gap_days": 2, "groups": [
            {"id": ids[key], "name": words[key], "machines": machines, "hours": [hours] * 4 + ["6", "0", "0"],
             **({"services": [services[key]]} if key in services else {}),
             **({"exceptions": [{"from": self.history.day(9), "through": self.history.day(10), "hours": "0",
                                 "reason": self.text["maintenance"]}]} if key == "milling" else {})}
            for key, (machines, hours) in MACHINES.items()]})
        for index, (key, (subject, material, work)) in enumerate(self.text["parts"].items()):
            order = self.parts_order(key, self.customers[index], subject, material, work, words)
            if key == "housings":
                # Hardened outside between the two machines; the calculation does not know that.
                steps = [{"id": self.uuid("cost", f"{key}-{group}"), "title": words[group], "group_id": ids[group],
                          "hours": str(hours)} for group, hours in work]
                steps.insert(1, {"id": self.uuid("step", key), "title": self.text["outside"], "external_days": 5})
                manufacturing.call("PUT", f"/v1/manufacturing/workload/orders/{order}/steps",
                                   {"expected_revision": 0, "steps": steps})
            elif key == "shafts":
                step = self.uuid("cost", f"{key}-turning")
                manufacturing.call("PUT", f"/v1/manufacturing/workload/orders/{order}/steps/{step}/done", {"done": True})
        # The assembly of the running project is behind it.
        project = self.history.counts["project_order"]
        jobs = manufacturing.call("GET", "/v1/manufacturing/workload")[1]["jobs"]
        steps = [step["id"] for step in next(job for job in jobs if job["id"] == project)["steps"]]
        path = f"/v1/manufacturing/workload/orders/{project}/steps"
        manufacturing.call("PUT", f"{path}/{steps[0]}/done", {"done": True})
        # Putting it into service began yesterday.
        manufacturing.call("PUT", f"{path}/{steps[1]}/begun", {"begun": True, "day": self.history.day(-1)})
        self.count("machine_groups", len(MACHINES))

    def parts_order(self, key, customer, subject, material, work, words):
        """A calculation of machine hours and its quotation, accepted and turned into an order unless it
        is the one still open. Returns the order."""
        quotation_id, order_id = self.uuid("calculation", key), self.uuid("order", key)
        path, hour = f"/v1/sales/quotations/{quotation_id}", {"value": "1", "unit": "H"}
        rate = lambda amount: {"amount": amount, "currency": "EUR", "per": hour}
        costs = [{"id": self.uuid("cost", f"{key}-{group}"), "kind": "labour", "title": words[group],
                  "quantity": {"value": str(hours), "unit": "H"}, "cost_rate": rate("62"), "charge_rate": rate("89")}
                 for group, hours in work]
        costs.append({"id": self.uuid("cost", f"{key}-material"), "kind": "material",
                      "title": self.text["material"].format(package=subject), "quantity": each(1),
                      "cost_rate": eur(material)})
        _, quotation = self.sales.call("POST", "/v1/sales/calculations", {
            "quotation_id": quotation_id, "subject": subject, "customer_id": customer,
            "delivery_date": self.history.day(PARTS_DUE[key]),
            "calculation": {"settings": {"material_markup_percent": "15", "reserve_percent": "5",
                                         "rounding_step": {"amount": "10.00", "currency": "EUR"}},
                            "packages": [{"id": self.uuid("package", key), "title": subject, "costs": costs}]}},
            expect=(201,))
        _, saved = self.sales.call("GET", f"{path}/calculation")
        _, offered = self.sales.call("POST", f"{path}/calculation/offer", {
            "expected_revision": saved["revision"], "expected_quotation_revision": quotation["revision"]})
        issued = self.issue(quotation_id, offered["revision"], timedelta(days=21))
        self.count("calculations")
        self.count("quotations")
        if key == "brackets":
            self.count("quotations_open")
            return None
        _, accepted = self.sales.call("POST", f"{path}/accept", {"expected_revision": issued["revision"]})
        self.sales.call("POST", f"{path}/conversion", {
            "command_id": self.uuid("conversion", key), "expected_revision": accepted["revision"],
            "order_id": order_id, "delivery_date": self.history.day(PARTS_DUE[key])}, expect=(201,))
        self.count("sales_orders")
        return order_id

    # -- optional functions ----------------------------------------------------------------------
    def company_functions(self):
        """Payments from the bank statement for both; the machine builder also records working time
        and has some hours on its orders."""
        registry, path = self.history.registry, "/v1/registry/functions"
        used = registry.call("GET", path)[1]
        if used["revision"] == 0:
            registry.call("PUT", path, {"expected_revision": 0, "working_time": not self.shop,
                                        "bank_statement": True, "workload": not self.shop})
            self.count("functions_switched_on")
        if self.shop:
            return
        # The hours of the project belong to its first work step, the assembly.
        step = {}
        if self.history.manufacturing is not None:
            project = self.history.uuid("order", "project")
            status, plan = self.history.manufacturing.call(
                "GET", f"/v1/manufacturing/workload/orders/{project}/steps", expect=(200, 403, 404))
            step = {"step": plan["steps"][0]["id"]} if status == 200 and plan["steps"] else {}
        for index, (order, days_ago, minutes) in enumerate(WORKED):
            registry.call("POST", "/v1/workspace/working-time", {
                "id": self.uuid("working-time", str(index)), "day": self.history.day(-days_ago), "minutes": minutes,
                "note": self.text["worked"][index % len(self.text["worked"])],
                "subject": {"kind": "sales_order", "id": self.history.uuid("order", order),
                            **(step if order == "project" else {})}},
                expect=(200, 201))
            self.count("working_times")
        # The drive units were built beforehand: their hours are on the assembly itself.
        status, _ = registry.call("POST", "/v1/workspace/working-time", {
            "id": self.uuid("working-time", "assembly"), "day": self.history.day(-1), "minutes": 195,
            "note": self.text["built_in"], "subject": {"kind": "assembly", "number": "BG-4002"}},
            expect=(200, 201, 400, 404, 422))
        self.count("working_times", int(status < 300))

    def run(self):
        offer = f"/v1/sales/quotations/{self.uuid('quotation', 'offer')}"
        if self.sales.call("GET", offer, expect=(200, 404))[0] == 200:
            return
        steps = [self.flat_rate, self.sales_texts, self.quotations, self.direct_order, self.calculations,
                 self.cartons, self.look_alikes, self.talks, self.kanban]
        if self.history.documents is not None:
            steps.append(self.inbox)
        if self.history.manufacturing is not None and not self.shop:
            steps += [self.measured_parts, self.drafted_machine, self.product_files, self.production]
        if self.history.registry is not None:
            steps.append(self.company_functions)
        # Each is an extra: an owner that refuses one leaves the others standing.
        for step in steps:
            try:
                step()
            except Exception as error:  # noqa: BLE001 - reported in the summary
                self.history.counts[f"{step.__name__}_error"] = str(error)[:300]

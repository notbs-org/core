"""The IT service provider demo company (profile `it-services`): a small team that sells time and flat
rates and has nothing on a shelf. Everything is invented. Its articles are services in hours (H) and
flat rates (LS); there are no goods, no stock and no bills of materials. Own assembly and the warehouse
are switched off, so neither shows; working time and the bank statement are switched on.

With Sales it gets a short history through the same public APIs and helpers as the other companies
(demo_history.py): a website at a fixed price whose hours run above the calculation, consulting by the
hour, a paid workshop, an invoice due on the day of the run, a project of its own, recurring invoices
and an open quotation.
With Procurement as well, the hosting provider's invoice, approved and overdue.

Loaded by seed_master_data.py --profile it-services with the same flags as the other profiles."""
from datetime import timedelta
from uuid import NAMESPACE_URL, uuid5

from demo_functions import FLAT, eur, no_assembly
from demo_history import History, HistoryError, e_invoice, each, hours

PROFILE = "it-services"
HOSTER = "L-20001"

COMPANY = {
    "legal_name": "Falkenwerk IT Services (Beispielfirma)",
    "address": {"street": "Beispielallee 9", "postal_code": "34117", "city": "Kassel", "country": "DE"},
    "contact_lines": ["Telefon +49 561 000000-0", "hallo@falkenwerk.example.com", "www.falkenwerk.example.com"],
    "vat_id": "DE000000005",
    "register_entry": "Amtsgericht Kassel HRB 000005",
    "bank": {"bank_name": "Beispielbank Kassel", "iban": "DE22600501010001234567", "bic": "SOLADEST600"},
    "footer_text": "Geschäftsführung: Mira Beispiel",
    "accent_color": "#0F5C6E",
}

# Services: (SKU, name, unit, internal cost, net sales price, sales text). LS is a flat rate.
SERVICES = [
    ("DL-1001", "IT-Beratung", "H", "52", "95", "Beratung vor Ort oder per Video, **abgerechnet nach Stunden**."),
    ("DL-1002", "Softwareentwicklung", "H", "60", "110", "Entwicklung, Tests und Dokumentation nach Aufwand."),
    ("DL-1003", "Fernwartung", "H", "46", "85", "Hilfe per Fernzugriff an Werktagen von 8 bis 17 Uhr."),
    ("DL-1004", "Website-Erstellung", FLAT, "840", "1500",
     "**Website zum Festpreis:**\n\n- Gestaltung und bis zu acht Seiten\n- Kontaktformular\n- Einweisung in die Pflege"),
    ("DL-1005", "Website-Wartung", FLAT, "18", "49", "Monatspauschale: Aktualisierungen, Sicherung und kleine Änderungen."),
    ("DL-1006", "Managed Hosting", FLAT, "11", "29", "Monatspauschale: Betrieb, Überwachung und tägliche Sicherung."),
    ("DL-1007", "KI-Workshop", FLAT, "420", "950", "Ein Tag für bis zu acht Personen, mit Beispielen aus Ihrem Betrieb."),
]


def _partner(code, name, role, contact, street, postal_code, city):
    address = {"street": street, "postal_code": postal_code, "city": city, "country": "DE"}
    return {"code": code, "name": name, "roles": [role], "profile": {
        "contact": f"{contact} <{'kunde' if role == 'customer' else 'rechnung'}.{code.lower()}@example.com>",
        "address": address,
        "delivery_address": address, "payment_days": 14, "currency": "EUR", "language": "de"}}


PARTNERS = [
    _partner(HOSTER, "Rechenzentrum Musterhost GmbH", "supplier", "Buchhaltung", "Serverstraße 1", "99084", "Erfurt"),
    _partner("K-10001", "Tischlerei Eichenmuster GmbH", "customer", "Jonas Muster", "Holzweg 4", "34117", "Kassel"),
    _partner("K-10002", "Hofladen Musterfeld", "customer", "Anna Beispiel", "Feldweg 12", "34233", "Fuldatal"),
    _partner("K-10003", "Beispiel & Probe Steuerberatung", "customer", "Petra Probe", "Marktplatz 3", "34117", "Kassel"),
    _partner("K-10004", "Autohaus Beispielring GmbH", "customer", "Max Mustermann", "Beispielring 20", "34123", "Kassel"),
    _partner("K-10005", "Praxis für Physiotherapie Musterhand", "customer", "Erika Beispiel", "Gartenstraße 7", "34119",
             "Kassel"),
    _partner("K-10006", "Metallbau Probestahl GmbH", "customer", "Tom Beispiel", "Industriestraße 15", "34123", "Kassel"),
]

# The website's calculation: (work, article or None, hours, cost and charge per hour without an article).
# 16 hours come to 1520 EUR, rounded to the price of 1500 EUR.
WEBSITE = (("Gestaltung und Inhalte", None, 8, "45", "80"), ("Umsetzung und Test", "DL-1002", 8, None, None))
# Recorded work: (order, working days ago, minutes, note). The website has 18.5 hours instead of 16.
WORKED = (("workshop", 7, 420, "Workshop beim Kunden"), ("website", 6, 240, "Entwurf der Startseite"),
          ("website", 5, 300, "Texte und Bilder eingepflegt"), ("website", 4, 210, "Umsetzung der Unterseiten"),
          ("consulting", 4, 210, "Bestandsaufnahme der Systeme"), ("website", 3, 180, "Kontaktformular"),
          ("consulting", 3, 270, "Konzept für die Schnittstelle"), ("website", 2, 180, "Korrekturen nach der Durchsicht"),
          ("consulting", 2, 240, "Schnittstelle zur Buchhaltung"), ("portal", 2, 150, "Anmeldung und Startseite"),
          ("consulting", 1, 330, "Schnittstelle, Testlauf"))


def data():
    articles = [{"sku": sku, "name": name, "kind": "service", "purchase_price": eur(cost, unit),
                 "sales_price": eur(sales, unit)} for sku, name, unit, cost, sales, _ in SERVICES]
    return {"partners": PARTNERS, "articles": articles, "company": COMPANY, "units": [FLAT]}


def stock():
    return {}


def quotation_id():
    """The open quotation, made last: with it the company counts as loaded."""
    return str(uuid5(NAMESPACE_URL, f"https://notbs.org/seed/{PROFILE}/history/quotation/offer"))


def flat():
    return {"value": "1", "unit": FLAT}


class ItServices:
    def __init__(self, clients, partner_ids):
        self.clients, self.sales = clients, clients.get("sales")
        self.partner_ids = partner_ids

    def website(self):
        """Sold at a fixed price from its calculation, confirmed and in work."""
        history = self.history
        quotation = history.uuid("quotation", "website")
        path = f"/v1/sales/quotations/{quotation}"
        costs = [{"id": history.uuid("cost", f"website-{index}"), "kind": "labour", "title": title,
                  "quantity": hours(planned),
                  **({"sku": sku} if sku else {"cost_rate": eur(cost, "H"), "charge_rate": eur(charge, "H")})}
                 for index, (title, sku, planned, cost, charge) in enumerate(WEBSITE)]
        _, draft = self.sales.call("POST", "/v1/sales/calculations", {
            "quotation_id": quotation, "subject": "Neue Website", "customer_id": history.ids["K-10001"],
            "calculation": {
                "settings": {"material_markup_percent": "0", "reserve_percent": "0",
                             "rounding_step": {"amount": "100.00", "currency": "EUR"}},
                "packages": [{"id": history.uuid("package", "website"), "title": "Website-Erstellung",
                              "sku": "DL-1004", "text": SERVICES[3][5], "costs": costs}]}}, expect=(201,))
        _, saved = self.sales.call("GET", f"{path}/calculation")
        _, offered = self.sales.call("POST", f"{path}/calculation/offer", {
            "expected_revision": saved["revision"], "expected_quotation_revision": draft["revision"]})
        _, issued = self.sales.call("POST", f"{path}/issue", {
            "expected_revision": offered["revision"], "valid_until": f"{history.day(14)}T16:00:00Z"})
        _, accepted = self.sales.call("POST", f"{path}/accept", {"expected_revision": issued["revision"]})
        self.sales.call("POST", f"{path}/conversion", {
            "command_id": history.uuid("conversion", "website"), "expected_revision": accepted["revision"],
            "order_id": history.uuid("order", "website"), "delivery_date": history.day(12)}, expect=(201,))
        for key in ("quotations", "calculations", "sales_orders"):
            history.count(key)

    def done(self, order, lines):
        for line in lines:
            _, order = self.sales.call("POST", f"/v1/sales/orders/{order['id']}/service-lines/{line['id']}/done")
        return order

    def billed(self, order, key, payment_days):
        """Everything done and invoiced."""
        order = self.done(order, order["lines"])
        _, invoice = self.sales.call("POST", f"/v1/sales/orders/{order['id']}/invoices", {
            "command_id": self.history.uuid("invoice", key), "expected_revision": order["revision"],
            "payment_days": payment_days}, expect=(201,))
        self.history.count("invoices")
        return invoice

    def orders(self):
        history = self.history
        # By the hour: the consulting is done and waits for its invoice, the development goes on.
        consulting = history.order("consulting", "K-10003", [
            {"sku": "DL-1001", "quantity": hours(8)}, {"sku": "DL-1002", "quantity": hours(80)}], 25)
        self.done(consulting, consulting["lines"][:1])
        workshop = history.order("workshop", "K-10004", [{"sku": "DL-1007", "quantity": flat()}], 2)
        invoice = self.billed(workshop, "workshop", 14)
        history.pay(invoice, "workshop", invoice["total"]["amount"], 0,
                    f"{history.text['transfer']} {invoice['invoice_number']}")
        # Invoices cannot be back-dated: this one is due on the day of the run and overdue the day after.
        support = history.order("support", "K-10005", [{"sku": "DL-1003", "quantity": hours(3)}], 2)
        self.billed(support, "support", 0)

    def own_project(self):
        """An order of the company for itself: it collects hours and is never billed."""
        self.sales.call("POST", "/v1/sales/internal-orders", {
            "command_id": self.history.uuid("order", "portal"), "title": "Eigenes Kundenportal"}, expect=(201,))
        self.history.count("sales_orders")

    def sales_texts(self):
        for sku, *_, text in SERVICES:
            article = self.history.article(sku)
            self.history.master.call("PUT", f"/v1/articles/{article['id']}/sales-text",
                                     {"expected_revision": article["revision"], "text": text})

    def recurring_invoices(self):
        """Two monthly flat rates: the hosting of this month is billed, the website care is due."""
        history = self.history
        month = history.today.replace(day=1).isoformat()
        for key, sku, title, customer, start in (
                ("hosting", "DL-1006", "Managed Hosting", "K-10006", month),
                ("care", "DL-1005", "Website-Wartung", "K-10002", history.day(-2))):
            recurring = history.uuid("recurring-invoice", key)
            self.sales.call("POST", "/v1/sales/recurring-invoices", {
                "id": recurring, "title": title, "interval": "month", "starts_on": start,
                "offer": {"customer_id": history.ids[customer], "lines": [{"sku": sku, "quantity": flat()}]}},
                expect=(200, 201))
            history.count("recurring_invoices")
            if key == "hosting":
                self.sales.call("POST", f"/v1/sales/recurring-invoices/{recurring}/invoices", {
                    "command_id": history.uuid("invoice", key), "period_from": month, "payment_days": 14},
                    expect=(200, 201))
                history.count("invoices")

    def hosting_bill(self):
        """Server capacity bought from the hosting provider; its invoice is approved and overdue."""
        history, text = self.history, "Serverkapazität und Datensicherung, Quartal"
        order = history.issue(history.stated_order("servers", HOSTER, [
            {"text": text, "quantity": each(1), "unit_price": eur("240")}]), "servers", 42)
        number = f"MH-{history.today.year}-2041"
        document = e_invoice("cii", number, history.day(-40), history.day(-10), order["supplier"]["name"],
                             order["purchase_order_number"], [("SERVER", text, "1", "240", "1")])
        path = "/v1/procurement/supplier-invoices"
        _, invoice = self.clients["procurement"].call("POST", f"{path}?file_name={number}.xml", document,
                                                      expect=(200, 201), content_type="application/xml")
        self.clients["procurement"].call("POST", f"{path}/{invoice['id']}/approval", {
            "expected_revision": invoice["revision"], "reason": "Mit der Bestellung verglichen"})
        history.count("supplier_invoices")

    def workday(self, ago):
        day = self.history.today
        while ago:
            day -= timedelta(days=1)
            ago -= day.weekday() < 5
        return day.isoformat()

    def company_functions(self):
        """Working time and payments from the bank statement, and the hours on the orders."""
        history, registry = self.history, self.clients["registry"]
        path = "/v1/registry/functions"
        if registry.call("GET", path)[1]["revision"] == 0:
            registry.call("PUT", path, {
                "expected_revision": 0, "warehouse": False, "working_time": True, "bank_statement": True})
        for index, (order, ago, minutes, note) in enumerate(WORKED):
            registry.call("POST", "/v1/workspace/working-time", {
                "id": history.uuid("working-time", str(index)), "day": self.workday(ago), "minutes": minutes,
                "note": note, "subject": {"kind": "sales_order", "id": history.uuid("order", order)}},
                expect=(200, 201))
            history.count("working_times")

    def run(self, data):
        no_assembly(self.clients)
        if self.sales is None:
            return {}
        # Inventory has nothing to do here, and Procurement only for the hosting provider's invoice.
        self.history = history = History({"inventory": None, "procurement": None, **self.clients}, data,
                                         self.partner_ids, profile=PROFILE, language="de")
        found = lambda key: self.sales.call("GET", f"/v1/sales/quotations/{history.uuid('quotation', key)}",
                                            expect=(200, 404))[0] == 200
        if found("offer"):
            return {}
        if found("website"):
            raise HistoryError("the IT service provider's history stopped half-way earlier; "
                               "reset the company and load again")
        self.website()
        self.orders()
        steps = [self.sales_texts, self.own_project, self.recurring_invoices]
        if history.procurement is not None:
            steps.append(self.hosting_bill)
        if history.registry is not None:
            steps.append(self.company_functions)
        # Each is an extra: an owner that does not know it yet leaves the others standing.
        for step in steps:
            try:
                step()
            except Exception as error:  # noqa: BLE001 - reported in the summary
                history.counts[f"{step.__name__}_error"] = str(error)[:300]
        history.quotation("offer", "K-10006", [
            {"sku": "DL-1001", "quantity": hours(6)}, {"sku": "DL-1002", "quantity": hours(24)}], valid_days=14)
        history.count("quotations_open")
        return history.counts

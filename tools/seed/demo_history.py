"""A few months of business for the machine-builder demos, German and English, through the owners'
public APIs.

seed_master_data.py calls this after the master data and the opening stock when it has the
Sales, Inventory and Procurement URLs. Everything is derived from the profile's fixed data, so
every run produces the same records; dates are relative to the day of the run. The services stamp
their own times, so the history shows in states and dates the commands take (delivery dates,
supplier confirmations, payment dates, validity), not in back-dated records.
"""
from datetime import date, datetime, time as clock, timedelta, timezone
from decimal import ROUND_HALF_UP, Decimal
from hashlib import sha256
import time
from urllib.parse import urlencode
from uuid import NAMESPACE_URL, uuid5
from xml.sax.saxutils import escape

EACH = "EA"
# The texts people would have typed, in the company's language.
TEXTS = {
    "en": {
        "bins": ("Shelf A, level 1", "Shelf A, level 2", "Shelf A, level 3", "Shelf B, level 1", "Shelf B, level 2",
                 "Floor space C"),
        "spare_version": "Hardened shaft, same fit", "machine_version": "Stronger mounting plate",
        "retrofit": "Service visit: additional part fitted", "inspection": "Annual inspection, no findings",
        "details": [{"name": "PLC software", "value": "2.4"}, {"name": "Remote maintenance set up"}],
        "part_replaced": "Worn part replaced, noise gone",
        "cases": (("Machine is noisy at full speed", "Kim Example, maintenance", "Lars Lager"),
                  ("Conveyor belt stops after ten minutes", "Kim Example, maintenance", "Lars Lager"),
                  ("Please check the settings after moving the machine", None, None),
                  ("Commission the machine and train the operators", "Kim Example, maintenance", "Lars Lager")),
        "commissioned": "Machine commissioned, acceptance run without findings", "transfer": "Transfer", "down_payment": "Down payment",
        "dispute": "Price per piece differs from the order; credit note requested",
        "approve": "Checked against the goods receipt", "count": "Counted on the shelf: two pieces damaged",
        "drawing": "Assembly drawing", "drawing_note": "Synthetic demo drawing, not to scale",
        "quotation": "Supplier quotation", "quotation_title": "Quotation for frames and housings",
        "quotation_lines": ["Synthetic demo document", "Prices per piece, delivery in 5 weeks"],
        "datasheet": "Data sheet", "datasheet_lines": ["Rated values, dimensions and connection diagram",
                                                       "Synthetic demo data sheet"],
        "manual": "Operating manual", "manual_lines": ["Safety notes, commissioning, maintenance intervals",
                                                        "Check the drive belts every 500 operating hours"],
        "catalog": "Catalogue of drives and gearboxes",
        "catalog_lines": ["Servo drives, geared motors and planetary gearboxes", "Selection by power and ratio"],
        "instalment": "Instalment", "credit": "Scratches on the parts, price reduction agreed",
        "support": "Remote support", "maintenance": "Maintenance contract", "licence": "Software licence, 5 users",
        "customer_order": "Customer purchase order", "customer_order_lines": [
            "Our order number {number}", "Please confirm the delivery date", "Synthetic demo document"],
        "order_drawing": "Customer drawing", "order_drawing_lines": [
            "Mounting position and connection points for {article}", "Synthetic demo drawing, not to scale"],
    },
    "de": {
        "bins": ("Regal A, Ebene 1", "Regal A, Ebene 2", "Regal A, Ebene 3", "Regal B, Ebene 1", "Regal B, Ebene 2",
                 "Bodenfläche C"),
        "spare_version": "Gehärtete Welle, gleiche Passung", "machine_version": "Verstärkte Montageplatte",
        "retrofit": "Serviceeinsatz: zusätzliches Teil eingebaut",
        "inspection": "Jährliche Inspektion ohne Befund",
        "details": [{"name": "SPS-Software", "value": "2.4"}, {"name": "Fernwartung eingerichtet"}],
        "part_replaced": "Verschlissenes Teil getauscht, Geräusch behoben",
        "cases": (("Maschine wird bei voller Drehzahl laut", "Kim Beispiel, Instandhaltung", "Lars Lager"),
                  ("Förderband bleibt nach zehn Minuten stehen", "Kim Beispiel, Instandhaltung", "Lars Lager"),
                  ("Bitte Einstellungen nach dem Umzug der Maschine prüfen", None, None),
                  ("Maschine in Betrieb nehmen und Bediener einweisen", "Kim Beispiel, Instandhaltung", "Lars Lager")),
        "commissioned": "Maschine in Betrieb genommen, Abnahmelauf ohne Befund", "transfer": "Überweisung",
        "down_payment": "Anzahlung", "dispute": "Stückpreis weicht von der Bestellung ab; Gutschrift angefordert",
        "approve": "Gegen den Wareneingang geprüft", "count": "Inventur am Regal: zwei Teile beschädigt",
        "drawing": "Zusammenbauzeichnung", "drawing_note": "Synthetische Demo-Zeichnung, nicht maßstäblich",
        "quotation": "Lieferantenangebot", "quotation_title": "Angebot für Gestelle und Gehäuse",
        "quotation_lines": ["Synthetisches Demo-Dokument", "Preise je Stück, Lieferzeit 5 Wochen"],
        "datasheet": "Datenblatt", "datasheet_lines": ["Nenndaten, Abmessungen und Anschlussplan",
                                                       "Synthetisches Demo-Datenblatt"],
        "manual": "Betriebsanleitung", "manual_lines": ["Sicherheitshinweise, Inbetriebnahme, Wartungsintervalle",
                                                        "Antriebsriemen alle 500 Betriebsstunden prüfen"],
        "catalog": "Katalog Antriebe und Getriebe",
        "catalog_lines": ["Servoantriebe, Getriebemotoren und Planetengetriebe",
                          "Auswahl nach Leistung und Übersetzung"],
        "instalment": "Teilzahlung", "credit": "Kratzer an den Teilen, Preisnachlass vereinbart",
        "support": "Fernwartung", "maintenance": "Wartungsvertrag", "licence": "Softwarelizenz, 5 Nutzer",
        "customer_order": "Bestellung des Kunden", "customer_order_lines": [
            "Unsere Bestellnummer {number}", "Bitte bestätigen Sie den Liefertermin", "Synthetisches Demo-Dokument"],
        "order_drawing": "Kundenzeichnung", "order_drawing_lines": [
            "Einbaulage und Anschlusspunkte für {article}", "Synthetische Demo-Zeichnung, nicht maßstäblich"],
    },
}
# Two project quotations with their internal calculation: an earlier one the assistant can learn from,
# and one whose second version is being written. Per package: title, text, own material in EUR and the
# hours of installation and commissioning.
PROJECTS = {
    "en": {
        "earlier": ("Unloading a milling machine", [
            ("Gripper and tool change", "Double gripper with quick-change plate.", "8400", 32, 12),
            ("Safety fence", "Fence with service door and light curtain.", "2600", 24, 4)],
            [("Project management", 40), ("Programming", 60)], [("Transport", "890.00"), ("Travel", "640.00")]),
        "project": ("Loading cell for a milling machine", [
            ("Robot and base", "Six-axis robot on a welded base, painted and levelled:\n\n"
                               "- Delivery and installation\n- Reference run with your parts", "34050", 60, 24),
            ("Gripper", "Gripper for **two sheet sizes** with part monitoring.", "11400", 64, 16),
            ("Safety fence", None, "2000", 40, 8),
            ("Conveyor", None, "3790", 52, 16),
            ("Control cabinet", "Cabinet with operating panel, wired and tested.", "6760", 92, 32)],
            [("Project management", 92), ("Programming", 80)], [("Travel", "1055.00")]),
        "estimate": "Unloading a lathe, first estimate",
        "parts": "Bought-in parts for {package}", "changed": 48,
    },
    "de": {
        "earlier": ("Entladung eines Fräszentrums", [
            ("Greifer und Werkzeugwechsel", "Doppelgreifer mit Schnellwechselplatte.", "8400", 32, 12),
            ("Schutzzaun", "Zaun mit Servicetür und Lichtvorhang.", "2600", 24, 4)],
            [("Projektleitung", 40), ("Programmierung", 60)], [("Transport", "890.00"), ("Reisekosten", "640.00")]),
        "project": ("Maschinenbeladung", [
            ("Roboter und Sockel", "Sechsachsroboter auf geschweißtem Sockel, lackiert und ausgerichtet:\n\n"
                                   "- Lieferung und Aufbau\n- Referenzlauf mit Ihren Teilen", "34050", 60, 24),
            ("Greifer", "Greifer für **zwei Blechformate** mit Teileüberwachung.", "11400", 64, 16),
            ("Schutzzaun", None, "2000", 40, 8),
            ("Zuführband", None, "3790", 52, 16),
            ("Schaltschrank", "Schrank mit Bedienpanel, verdrahtet und geprüft.", "6760", 92, 32)],
            [("Projektleitung", 92), ("Programmierung", 80)], [("Reisekosten", "1055.00")]),
        "estimate": "Entladung einer Drehmaschine, erste Schätzung",
        "parts": "Zukaufteile für {package}", "changed": 48,
    },
}
# Rising and falling purchase prices, relative to the article's price, for successive orders.
PRICE_STEPS = ([Decimal("0.91"), Decimal("0.95"), Decimal("1"), Decimal("1.06")],
               [Decimal("1.09"), Decimal("1.04"), Decimal("1"), Decimal("0.94")])
# When those orders were placed, days ago, and how long each took to arrive.
PRICE_DAYS = ((290, 9), (201, 12), (112, 18), (25, 11))
# Bought long ago and never needed since: days ago and pieces.
SLOW_MOVERS = ((620, 24), (480, 10), (395, 36))
SALES_PRICE_CHANGES = (Decimal("1.04"), Decimal("1.035"), Decimal("0.97"), Decimal("1.05"), Decimal("1.02"))


# Synthetic VAT IDs in the form of the country, and tariff number and weight in kg of two articles.
VAT_IDS = {"AT": "ATU12345678", "NL": "NL123456789B01", "IT": "IT12345678901", "FR": "FR12345678901"}
CUSTOMS = (("84799070", "0.85"), ("73181589", "0.012"))


class HistoryError(Exception):
    pass


def each(value):
    return {"value": str(value), "unit": EACH}


def hours(value):
    return {"value": str(value), "unit": "H"}


def cents(value):
    return format(Decimal(value).quantize(Decimal("0.01"), rounding=ROUND_HALF_UP), "f")


def canonical(value):
    """A unit price as canonical decimal text: at most two decimals, no trailing zeros."""
    text = cents(value)
    return text.rstrip("0").rstrip(".") if "." in text else text


def eventually(check, what, timeout=120):
    deadline = time.monotonic() + timeout
    delay = 0.25
    while True:
        result = check()
        if result:
            return result
        if time.monotonic() > deadline:
            raise HistoryError(f"timed out waiting for {what}")
        time.sleep(delay)
        delay = min(delay * 1.5, 2)


def pdf(title, lines):
    """A small, structurally valid synthetic PDF with one page of text."""
    quoted = lambda line: line.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")
    text = " ".join(f"({quoted(line)}) Tj T*" for line in [title, *lines])
    stream = f"BT /F1 11 Tf 14 TL 56 780 Td {text} ET".encode("latin-1", "replace")
    objects = [b"<< /Type /Catalog /Pages 2 0 R >>",
               b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
               b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R "
               b"/Resources << /Font << /F1 5 0 R >> >> >>",
               b"<< /Length %d >>\nstream\n" % len(stream) + stream + b"\nendstream",
               b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"]
    out, offsets = b"%PDF-1.4\n", []
    for number, body in enumerate(objects, start=1):
        offsets.append(len(out))
        out += b"%d 0 obj\n" % number + body + b"\nendobj\n"
    table = len(out)
    out += b"xref\n0 %d\n0000000000 65535 f \n" % (len(objects) + 1)
    out += b"".join(b"%010d 00000 n \n" % offset for offset in offsets)
    out += b"trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (len(objects) + 1, table)
    return out


def e_invoice(syntax, number, issued, due, seller, order_number, lines):
    """A small synthetic e-invoice, CII or UBL. `lines` are (sku, name, quantity, price, price basis) with 19% VAT,
    or with the VAT percent as a sixth item."""
    lines = [(*line[:5], line[5] if len(line) > 5 else "19") for line in lines]
    nets = [Decimal(cents(Decimal(quantity) * Decimal(price) / Decimal(basis))) for _, _, quantity, price, basis, _ in lines]
    net = sum(nets, Decimal(0))
    bases = {}
    for (*_, percent), line_net in zip(lines, nets):
        bases[percent] = bases.get(percent, Decimal(0)) + line_net
    taxes = [(percent, basis, Decimal(cents(basis * Decimal(percent) / 100)))
             for percent, basis in sorted(bases.items(), key=lambda item: Decimal(item[0]))]
    vat = sum((amount for *_, amount in taxes), Decimal(0))
    gross = net + vat
    seller = escape(seller)
    if syntax == "cii":
        items = "".join(
            f"<ram:IncludedSupplyChainTradeLineItem><ram:AssociatedDocumentLineDocument><ram:LineID>{n}</ram:LineID>"
            f"</ram:AssociatedDocumentLineDocument><ram:SpecifiedTradeProduct><ram:BuyerAssignedID>{escape(sku)}"
            f"</ram:BuyerAssignedID><ram:Name>{escape(name)}</ram:Name></ram:SpecifiedTradeProduct>"
            f"<ram:SpecifiedLineTradeAgreement><ram:NetPriceProductTradePrice><ram:ChargeAmount>{price}</ram:ChargeAmount>"
            f"<ram:BasisQuantity unitCode=\"H87\">{basis}</ram:BasisQuantity>"
            f"</ram:NetPriceProductTradePrice></ram:SpecifiedLineTradeAgreement><ram:SpecifiedLineTradeDelivery>"
            f"<ram:BilledQuantity unitCode=\"H87\">{quantity}</ram:BilledQuantity></ram:SpecifiedLineTradeDelivery>"
            f"<ram:SpecifiedLineTradeSettlement><ram:ApplicableTradeTax><ram:TypeCode>VAT</ram:TypeCode>"
            f"<ram:CategoryCode>S</ram:CategoryCode><ram:RateApplicablePercent>{percent}</ram:RateApplicablePercent>"
            f"</ram:ApplicableTradeTax><ram:SpecifiedTradeSettlementLineMonetarySummation><ram:LineTotalAmount>"
            f"{line_net}</ram:LineTotalAmount></ram:SpecifiedTradeSettlementLineMonetarySummation>"
            f"</ram:SpecifiedLineTradeSettlement></ram:IncludedSupplyChainTradeLineItem>"
            for n, ((sku, name, quantity, price, basis, percent), line_net) in enumerate(zip(lines, nets), 1))
        day = lambda value: value.replace("-", "")
        return (
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<rsm:CrossIndustryInvoice xmlns:rsm="urn:un:unece:uncefact:data:standard:CrossIndustryInvoice:100" '
            'xmlns:ram="urn:un:unece:uncefact:data:standard:ReusableAggregateBusinessInformationEntity:100" '
            'xmlns:udt="urn:un:unece:uncefact:data:standard:UnqualifiedDataType:100">'
            f"<rsm:ExchangedDocument><ram:ID>{number}</ram:ID><ram:TypeCode>380</ram:TypeCode><ram:IssueDateTime>"
            f'<udt:DateTimeString format="102">{day(issued)}</udt:DateTimeString></ram:IssueDateTime></rsm:ExchangedDocument>'
            f"<rsm:SupplyChainTradeTransaction>{items}<ram:ApplicableHeaderTradeAgreement><ram:SellerTradeParty>"
            f"<ram:Name>{seller}</ram:Name></ram:SellerTradeParty><ram:BuyerOrderReferencedDocument>"
            f"<ram:IssuerAssignedID>{order_number}</ram:IssuerAssignedID></ram:BuyerOrderReferencedDocument>"
            "</ram:ApplicableHeaderTradeAgreement><ram:ApplicableHeaderTradeDelivery/>"
            "<ram:ApplicableHeaderTradeSettlement><ram:InvoiceCurrencyCode>EUR</ram:InvoiceCurrencyCode>"
            + "".join(
                f"<ram:ApplicableTradeTax><ram:CalculatedAmount>{amount}</ram:CalculatedAmount>"
                f"<ram:TypeCode>VAT</ram:TypeCode><ram:BasisAmount>{basis}</ram:BasisAmount>"
                f"<ram:CategoryCode>S</ram:CategoryCode><ram:RateApplicablePercent>{percent}"
                "</ram:RateApplicablePercent></ram:ApplicableTradeTax>" for percent, basis, amount in taxes) +
            "<ram:SpecifiedTradePaymentTerms><ram:Description>#SKONTO#TAGE=10#PROZENT=2.00#</ram:Description>"
            f'<ram:DueDateDateTime><udt:DateTimeString format="102">{day(due)}</udt:DateTimeString></ram:DueDateDateTime>'
            "</ram:SpecifiedTradePaymentTerms><ram:SpecifiedTradeSettlementHeaderMonetarySummation>"
            f"<ram:LineTotalAmount>{net}</ram:LineTotalAmount><ram:TaxBasisTotalAmount>{net}</ram:TaxBasisTotalAmount>"
            f'<ram:TaxTotalAmount currencyID="EUR">{vat}</ram:TaxTotalAmount><ram:GrandTotalAmount>{gross}'
            f"</ram:GrandTotalAmount><ram:DuePayableAmount>{gross}</ram:DuePayableAmount>"
            "</ram:SpecifiedTradeSettlementHeaderMonetarySummation></ram:ApplicableHeaderTradeSettlement>"
            "</rsm:SupplyChainTradeTransaction></rsm:CrossIndustryInvoice>").encode()
    amount = lambda value: f'currencyID="EUR">{value}'
    items = "".join(
        f"<cac:InvoiceLine><cbc:ID>{n}</cbc:ID><cbc:InvoicedQuantity unitCode=\"H87\">{quantity}</cbc:InvoicedQuantity>"
        f"<cbc:LineExtensionAmount {amount(line_net)}</cbc:LineExtensionAmount><cac:Item><cbc:Name>{escape(name)}</cbc:Name>"
        f"<cac:BuyersItemIdentification><cbc:ID>{escape(sku)}</cbc:ID></cac:BuyersItemIdentification>"
        f"<cac:ClassifiedTaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>{percent}</cbc:Percent><cac:TaxScheme><cbc:ID>VAT</cbc:ID>"
        f"</cac:TaxScheme></cac:ClassifiedTaxCategory></cac:Item><cac:Price><cbc:PriceAmount {amount(price)}"
        f"</cbc:PriceAmount><cbc:BaseQuantity unitCode=\"H87\">{basis}</cbc:BaseQuantity></cac:Price></cac:InvoiceLine>"
        for n, ((sku, name, quantity, price, basis, percent), line_net) in enumerate(zip(lines, nets), 1))
    return (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<Invoice xmlns="urn:oasis:names:specification:ubl:schema:xsd:Invoice-2" '
        'xmlns:cac="urn:oasis:names:specification:ubl:schema:xsd:CommonAggregateComponents-2" '
        'xmlns:cbc="urn:oasis:names:specification:ubl:schema:xsd:CommonBasicComponents-2">'
        f"<cbc:ID>{number}</cbc:ID><cbc:IssueDate>{issued}</cbc:IssueDate><cbc:DueDate>{due}</cbc:DueDate>"
        "<cbc:InvoiceTypeCode>380</cbc:InvoiceTypeCode><cbc:DocumentCurrencyCode>EUR</cbc:DocumentCurrencyCode>"
        f"<cac:OrderReference><cbc:ID>{order_number}</cbc:ID></cac:OrderReference>"
        f"<cac:AccountingSupplierParty><cac:Party><cac:PartyLegalEntity><cbc:RegistrationName>{seller}"
        "</cbc:RegistrationName></cac:PartyLegalEntity></cac:Party></cac:AccountingSupplierParty>"
        f"<cac:TaxTotal><cbc:TaxAmount {amount(vat)}</cbc:TaxAmount>"
        + "".join(
            f"<cac:TaxSubtotal><cbc:TaxableAmount {amount(basis)}</cbc:TaxableAmount><cbc:TaxAmount {amount(tax)}"
            f"</cbc:TaxAmount><cac:TaxCategory><cbc:ID>S</cbc:ID><cbc:Percent>{percent}</cbc:Percent><cac:TaxScheme>"
            "<cbc:ID>VAT</cbc:ID></cac:TaxScheme></cac:TaxCategory></cac:TaxSubtotal>" for percent, basis, tax in taxes)
        + "</cac:TaxTotal>"
        f"<cac:LegalMonetaryTotal><cbc:LineExtensionAmount {amount(net)}</cbc:LineExtensionAmount>"
        f"<cbc:TaxExclusiveAmount {amount(net)}</cbc:TaxExclusiveAmount><cbc:TaxInclusiveAmount {amount(gross)}"
        f"</cbc:TaxInclusiveAmount><cbc:PayableAmount {amount(gross)}</cbc:PayableAmount></cac:LegalMonetaryTotal>"
        f"{items}</Invoice>").encode()


def plan(data, stock):
    """Which articles and partners play which part. Pure: the same data gives the same plan."""
    partners = {p["code"]: p for p in data["partners"]}
    eur = lambda code: partners[code]["profile"]["currency"] == "EUR"
    suppliers = sorted(code for code, p in partners.items() if "supplier" in p["roles"] and eur(code))
    customers = sorted(code for code, p in partners.items() if "customer" in p["roles"] and eur(code))

    def usable(kind):
        return [a["sku"] for a in data["articles"] if a["kind"] == kind
                and a["sales_price"]["per"]["value"] == "1"
                and a.get("preferred_supplier", {}).get("supplier") in suppliers]

    spares, parts = usable("spare_part"), usable("bought_in_part")
    machines = [a["sku"] for a in data["articles"] if a["kind"] == "machine"][:10]
    services = [a["sku"] for a in data["articles"] if a["kind"] == "service"]
    # A customer in another EU country: delivered there, invoiced without German VAT.
    abroad = [code for code in customers[17:] if partners[code]["profile"]["address"]["country"] != "DE"]
    if (len(spares) < 10 or len(parts) < 22 or len(machines) < 10 or len(customers) < 22 or not suppliers
            or not abroad):
        raise HistoryError("the profile has too few articles or partners for the demo history")
    machine_supplier = next((code for code in suppliers if partners[code]["category"] == "structural"),
                            suppliers[0])
    result = {
        "machines": machines, "services": services, "customers": customers,
        "machine_supplier": machine_supplier,
        "order_spares": spares[:6], "order_parts": parts[:4],
        "price_parts": spares[6:9] + parts[4:7],
        "state_parts": parts[7:12],
        "minimum_above": parts[12:17], "minimum_below": parts[17:22],
        "versioned": spares[6],
        # Has no supplier: the order that needs it is blocked.
        "missing": spares[9],
        "abroad": abroad[0],
    }
    # The structure (demo_structure.py): bought parts of the machine's bill of materials, by family,
    # and the parts whose lifecycle changes: a valve phased out for its successor, a blocked part.
    def family(*names, skip=0):
        found = [sku for sku in parts[22:] if any(data_names[sku].startswith(name) for name in names)]
        if len(found) <= skip:
            raise HistoryError(f"the profile has no {names[0]} for the bill of materials")
        return found[skip]
    data_names = {a["sku"]: a["name"] for a in data["articles"]}
    valves = ("Solenoid valve", "Magnetventil")
    result["lifecycle"] = [family(*valves), family(*valves, skip=1), family("Contactor", "Schütz")]
    result["bom_parts"] = [
        family("Servo motor", "Servoantrieb"), family("Servo drive", "Servoregler"),
        family("Planetary gearbox", "Planetengetriebe"), family("Coupling", "Kupplung"),
        family("Inductive sensor", "Induktiver Näherungsschalter"), result["lifecycle"][0],
        family("PLC CPU", "SPS-Zentralbaugruppe"), family("Aluminium profile", "Aluminium-Strebenprofil"),
        family("Protective fence panel", "Schutzzaun-Element"), family("Leveling foot", "Stellfuß")]
    # The plausibility demo: a draft machine without its control cable and with another valve, the
    # one whose purchase price differs most from the successor's.
    result["bom_cable"] = family("Control cable", "Steuerleitung")
    prices = {a["sku"]: Decimal(a["purchase_price"]["amount"]) for a in data["articles"] if a.get("purchase_price")}
    successor = result["lifecycle"][1]
    others = [sku for sku in parts[22:] if any(data_names[sku].startswith(name) for name in valves)
              and sku not in result["lifecycle"] and sku in prices]
    if not others or successor not in prices:
        raise HistoryError("the profile has no second valve for the bill of materials")
    result["bom_valve"] = max(others, key=lambda sku: (max(prices[sku], prices[successor])
                                                        / min(prices[sku], prices[successor]), sku))
    # Two more machine families (demo_structure.py): the cheapest and the dearest of a family, for a
    # reference and for the much pricier replacement in its draft.
    def by_price(*names, dearest=False):
        found = [sku for sku in parts[22:] if any(data_names[sku].startswith(name) for name in names)
                 and sku in prices and sku not in result["lifecycle"]]
        if not found:
            raise HistoryError(f"the profile has no {names[0]} for the bill of materials")
        return (max if dearest else min)(found, key=lambda sku: (prices[sku], sku))
    servo, _, _, coupling, sensor, _, _, _, fence, foot = result["bom_parts"]
    families = {
        "axis": family("Linear axis belt", "Linearantrieb Zahnriemen"), "servo": servo, "coupling": coupling,
        "chain": family("Cable chain", "Energiekette"), "compact": family("Compact cylinder", "Kompaktzylinder"),
        "valve": successor, "sensor": sensor, "damper": family("Shock absorber", "Stoßdämpfer"),
        "rail": family("Linear guide rail", "Profilschiene"), "carriage": family("Guide carriage", "Führungswagen"),
        "curtain": by_price("Safety light curtain", "Sicherheitslichtgitter"), "fence": fence,
        "service": family("Service unit", "Wartungseinheit"), "island": family("Valve island", "Ventilinsel"),
        "pressure": family("Pressure switch", "Druckschalter"), "hmi": by_price("HMI touch panel", "Bedienpanel"),
        "foot": foot, "frame": by_price("Machine frame", "Maschinengestell"),
        "screw": family("Ball screw", "Kugelgewindetrieb"), "encoder": family("Rotary encoder", "Drehgeber"),
        "cylinder": family("Pneumatic cylinder", "Pneumatikzylinder"),
        "light": family("Photoelectric sensor", "Lichttaster"), "cover": family("Sheet metal cover", "Blechabdeckung"),
        "worm": family("Worm gearbox", "Schneckengetriebe"), "pulley": family("Timing pulley", "Zahnriemenscheibe"),
        "supply": by_price("Power supply", "Netzteil"), "supply_dear": by_price("Power supply", "Netzteil", dearest=True),
        "cable": result["bom_cable"],
    }
    result["bom_families"] = families
    # Parts nothing else in the story needs: the slow movers.
    named = {sku for value in result.values() for sku in (value if isinstance(value, list) else [value])
             if isinstance(sku, str)}
    idle = [sku for sku in parts[22:] if sku not in stock and sku not in named and sku not in families.values()]
    if len(idle) < len(SLOW_MOVERS):
        raise HistoryError("the profile has too few parts for the slow movers")
    result["slow_movers"] = idle[-len(SLOW_MOVERS):]
    # Enough stock for the orders, some for the bins and the versions, little below the minimum.
    extra = {sku: 30 for sku in result["order_spares"]}
    extra.update({sku: 400 for sku in result["order_parts"]})
    extra.update({sku: 80 for sku in result["minimum_above"]})
    extra.update({sku: 3 for sku in result["minimum_below"]})
    extra[result["versioned"]] = 12
    stock.update(extra)
    stock.pop(result["missing"], None)
    # The machine families' parts are mostly in stock; the touch panel and the light curtain are not.
    for key, sku in families.items():
        if key in ("hmi", "curtain"):
            stock.pop(sku, None)
        elif key != "supply_dear":
            stock[sku] = max(stock.get(sku, 0), 24)
    return result


class History:
    def __init__(self, clients, data, partner_ids, today=None, profile="machine-builder", language="en"):
        self.language = language
        self.manufacturing = clients.get("manufacturing")
        self.master, self.sales = clients["master"], clients["sales"]
        self.inventory, self.procurement = clients["inventory"], clients["procurement"]
        self.documents, self.registry = clients.get("documents"), clients.get("registry")
        self.data, self.ids = data, partner_ids
        self.articles = {a["sku"]: a for a in data["articles"]}
        self.today = today or datetime.now(timezone.utc).date()
        self.counts = {}
        self.profile, self.text = profile, TEXTS[language]
        self.received = []
        self.customer_of = {}

    # -- helpers ---------------------------------------------------------------------------------
    def uuid(self, kind, key):
        return str(uuid5(NAMESPACE_URL, f"https://notbs.org/seed/{self.profile}/history/{kind}/{key}"))

    def count(self, key, by=1):
        self.counts[key] = self.counts.get(key, 0) + by

    def day(self, offset):
        return (self.today + timedelta(days=offset)).isoformat()

    def article(self, sku):
        return self.master.call("GET", f"/v1/articles:find-by-sku?{urlencode({'sku': sku})}")[1]

    def set_commercial(self, sku, **changes):
        article = self.article(sku)
        stored = article.get("commercial") or {}
        facts = {key: stored[key] for key in ("kind", "sales_price", "purchase_price", "preferred_supplier",
                                              "minimum_stock", "serial_numbered", "lot_tracked")
                 if key in stored}
        facts = {"kind": "goods", **facts, **changes}
        self.master.call("POST", f"/v1/articles/{article['id']}/set-commercial",
                         {"expected_revision": article["revision"], **facts})

    def scaled(self, price, factor):
        return {**price, "amount": canonical(Decimal(price["amount"]) * factor)}

    # -- master data -----------------------------------------------------------------------------
    def master_data(self, roles):
        supplier = {"partner_id": self.ids[roles["machine_supplier"]], "lead_time_days": 35}
        for sku in roles["machines"]:
            self.set_commercial(sku, preferred_supplier=supplier, serial_numbered=True)
        for sku in roles["minimum_above"] + roles["minimum_below"]:
            self.set_commercial(sku, minimum_stock=each(20))
        article = self.article(roles["missing"])
        stored = article.get("commercial") or {}
        facts = {key: stored[key] for key in ("kind", "sales_price", "purchase_price") if key in stored}
        self.master.call("POST", f"/v1/articles/{article['id']}/set-commercial",
                         {"expected_revision": article["revision"], **facts})
        self.count("articles_with_minimum_stock", len(roles["minimum_above"] + roles["minimum_below"]))

    def release_version(self, sku, reason):
        article = self.article(sku)
        versions = f"/v1/articles/{article['id']}/versions"
        _, draft = self.master.call("POST", versions, {"reason": reason}, expect=(201,))
        _, released = self.master.call("POST", f"{versions}/{draft['id']}/release",
                                       {"expected_revision": draft["revision"], "replaces_previous": True})
        self.count("versions_released")
        return released

    def change_sales_prices(self, skus):
        for sku, factor in zip(skus, SALES_PRICE_CHANGES):
            self.set_commercial(sku, sales_price=self.scaled(self.articles[sku]["sales_price"], factor))
            self.count("sales_prices_changed")

    # -- inventory -------------------------------------------------------------------------------
    def bins(self, skus):
        """Six bins in the warehouse and part of the free stock of some articles put away there."""
        warehouse = self.inventory.call("GET", "/v1/inventory/warehouses?limit=1")[1]["rows"][0]
        path = f"/v1/inventory/warehouses/{warehouse['id']}"
        revision = warehouse["revision"]
        locations = []
        for code, name in zip(("A-01", "A-02", "A-03", "B-01", "B-02", "C-01"), self.text["bins"]):
            _, location = self.inventory.call("POST", f"{path}/locations",
                                              {"expected_revision": revision, "code": code, "name": name},
                                              expect=(201,))
            revision = location["warehouse_revision"]
            locations.append(location["id"])
        for index, (sku, quantity) in enumerate(skus):
            self.inventory.call("POST", "/v1/inventory/shelf-moves", {
                "command_id": self.uuid("placement", sku), "to_location_id": locations[index % len(locations)],
                "warehouse_id": warehouse["id"], "sku": sku,
                "quantity": {"value": str(quantity), "unit": "EA"}}, expect=(200, 201))
        self.count("bins", len(locations))
        self.count("bin_placements", len(skus))

    # -- procurement -----------------------------------------------------------------------------
    def purchase_order(self, purchase_order_id):
        return self.procurement.call("GET", f"/v1/procurement/order-purchase-orders/{purchase_order_id}")[1]

    def stated_order(self, key, supplier, lines):
        _, order = self.procurement.call("POST", "/v1/procurement/order-purchase-orders", {
            "command_id": self.uuid("purchase", key), "supplier_id": self.ids[supplier],
            "lines": lines}, expect=(201,))
        self.count("purchase_orders")
        return order

    def issue(self, order, key, days_ago=0):
        _, issued = self.procurement.call(
            "POST", f"/v1/procurement/order-purchase-orders/{order['purchase_order_id']}/issue",
            {"command_id": self.uuid("issue", key), "expected_revision": order["revision"],
             **({"issued_on": self.day(-days_ago)} if days_ago else {})})
        return issued

    def confirm(self, order, key, days):
        current = self.purchase_order(order["purchase_order_id"])
        _, confirmed = self.procurement.call(
            "POST", f"/v1/procurement/order-purchase-orders/{order['purchase_order_id']}/supplier-confirmation",
            {"command_id": self.uuid("confirm", key), "expected_revision": current["revision"],
             "delivery_date": self.day(days), "supplier_reference": f"AB-{70000 + len(key) * 97 + days * 13}"})
        self.count("purchase_orders_confirmed")
        return confirmed

    def receive(self, order, key, quantities=None, days_ago=0, not_accepted=None):
        """Book goods against an issued order once Inventory knows it; all of every line by default.
        `not_accepted` names goods sent back as `{sku: (quantity, reason, note)}`."""
        path = f"/v1/inventory/purchase-orders/{order['purchase_order_id']}/receipts"
        eventually(lambda: self.inventory.call("GET", path, expect=(200, 404))[0] == 200,
                   f"purchase order {order['purchase_order_id']} in Inventory")
        lines = [{"line_id": line["line_id"],
                  "quantity": each((quantities or {}).get(line["sku"], line["quantity"]["value"]))}
                 for line in order["lines"]]
        refused = [{"line_id": line["line_id"], "quantity": each(quantity), "reason": reason, "note": note}
                   for line in order["lines"]
                   for quantity, reason, note in [(not_accepted or {}).get(line["sku"], (0, "", ""))] if quantity]
        self.inventory.call("POST", path, {"command_id": self.uuid("receipt", key), "lines": lines,
                                           **({"not_accepted": refused} if refused else {}),
                                           **({"received_on": self.day(-days_ago)} if days_ago else {})},
                            expect=(201,))
        self.count("goods_receipts")
        if quantities is None:
            self.received.append(order)
        else:
            self.count("goods_receipts_partial")

    def price_history(self, roles):
        """Four purchases of each article over the past months, some prices rising and some falling, one
        delivery later than confirmed. The last purchase of the versioned article already orders its new version."""
        by_supplier = {}
        for sku in roles["price_parts"]:
            by_supplier.setdefault(self.articles[sku]["preferred_supplier"]["supplier"], []).append(sku)
        last = {}
        for step in range(len(PRICE_STEPS[0])):
            if step == len(PRICE_STEPS[0]) - 1:
                self.release_version(roles["versioned"], self.text["spare_version"])
            orders = []
            for supplier, skus in sorted(by_supplier.items()):
                lines = []
                for sku in skus:
                    factors = PRICE_STEPS[roles["price_parts"].index(sku) % 2]
                    price = self.scaled(self.articles[sku]["purchase_price"], factors[step])
                    last[sku] = price
                    lines.append({"sku": sku, "quantity": each(10 + 5 * step), "unit_price": price})
                key = f"price-{step}-{supplier}"
                ordered, took = PRICE_DAYS[step]
                order = self.issue(self.stated_order(key, supplier, lines), key, ordered)
                self.confirm(order, key, 12 - ordered)
                orders.append((key, order))
            for index, (key, order) in enumerate(orders):
                self.receive(order, key, days_ago=ordered - took - index % 3)
        self.last_purchases = [order for _, order in orders]
        # Fully received stock purchases, the latest first: what suppliers invoice.
        self.invoiceable = [order for order in reversed(self.received)]
        for sku, price in last.items():
            self.set_commercial(sku, purchase_price=price)
        self.count("price_history_articles", len(last))

    def slow_movers(self, roles):
        for sku, (days_ago, pieces) in zip(roles["slow_movers"], SLOW_MOVERS):
            key = f"slow-{sku}"
            supplier = self.articles[sku]["preferred_supplier"]["supplier"]
            order = self.issue(self.stated_order(key, supplier, [{"sku": sku, "quantity": each(pieces)}]),
                               key, days_ago)
            self.receive(order, key, days_ago=days_ago - 14)
            self.count("slow_movers")

    def purchase_states(self, roles):
        """Stock purchases in each open state: draft, unconfirmed, confirmed, overdue, partly received."""
        states = ("draft", "unconfirmed", "confirmed", "overdue", "partly_received")
        for state, sku in zip(states, roles["state_parts"]):
            supplier = self.articles[sku]["preferred_supplier"]["supplier"]
            key = f"state-{state}"
            order = self.stated_order(key, supplier, [{"sku": sku, "quantity": each(30)}])
            if state == "draft":
                continue
            order = self.issue(order, key)
            if state in ("confirmed", "partly_received"):
                # Due within two days: the warehouse sees the goods coming in its tasks.
                self.confirm(order, key, 12 if state == "confirmed" else 2)
            elif state == "overdue":
                self.confirm(order, key, -4)
            if state == "partly_received":
                self.receive(order, key, {sku: 10})

    # -- sales -----------------------------------------------------------------------------------
    def quotation(self, key, customer, lines, valid_days=30, decision=None):
        quotation_id = self.uuid("quotation", key)
        offer = {"customer_id": self.ids[customer], "lines": lines}
        _, current = self.sales.call("POST", "/v1/sales/quotations", {"id": quotation_id, "offer": offer},
                                     expect=(201,))
        self.count("quotations")
        if decision == "draft":
            return current
        valid_until = datetime.combine(self.today + timedelta(days=valid_days), clock(16), timezone.utc)
        path = f"/v1/sales/quotations/{quotation_id}"
        _, current = self.sales.call("POST", f"{path}/issue", {"expected_revision": current["revision"],
                                                               "valid_until": valid_until.isoformat()})
        if decision in ("accept", "decline"):
            _, current = self.sales.call("POST", f"{path}/{decision}", {"expected_revision": current["revision"]})
        return current

    def calculated(self, key, customer, services):
        """A project quotation issued from its internal calculation; returns it with the calculation."""
        words = PROJECTS[self.language]
        subject, packages, shared, other = words[key]
        installation, commissioning = services[0], services[1]

        def labour(name, sku, value, title=None):
            return {"id": self.uuid("cost", f"{key}-{name}"), "kind": "labour", "sku": sku,
                    "quantity": hours(value), **({"title": title} if title else {})}

        quotation_id = self.uuid("quotation", key)
        path = f"/v1/sales/quotations/{quotation_id}"
        self.sales.call("POST", "/v1/sales/quotations", {"id": quotation_id, "offer": {
            "customer_id": self.ids[customer], "lines": [], "subject": subject}}, expect=(201,))
        calculation = {
            "settings": {"material_markup_percent": "15", "reserve_percent": "5",
                         "rounding_step": {"amount": "100.00", "currency": "EUR"}},
            "packages": [{
                "id": self.uuid("package", f"{key}-{index}"), "title": title, **({"text": text} if text else {}),
                "costs": [{"id": self.uuid("cost", f"{key}-{index}-parts"), "kind": "material",
                           "title": words["parts"].format(package=title), "quantity": each(1),
                           "cost_rate": {"amount": material, "currency": "EUR", "per": each(1)}},
                          labour(f"{index}-installation", installation, first),
                          labour(f"{index}-commissioning", commissioning, second)],
            } for index, (title, text, material, first, second) in enumerate(packages)],
            "shared": [labour(f"shared-{index}", commissioning, value, title)
                       for index, (title, value) in enumerate(shared)]
                      + [{"id": self.uuid("cost", f"{key}-other-{index}"), "kind": "other", "title": title,
                          "amount": {"amount": value, "currency": "EUR"}}
                         for index, (title, value) in enumerate(other)],
        }
        _, saved = self.sales.call("PUT", f"{path}/calculation", {"expected_revision": 0, "calculation": calculation})
        self.sales.call("POST", f"{path}/calculation/offer", {"expected_revision": saved["revision"],
                                                              "expected_quotation_revision": 1})
        valid_until = datetime.combine(self.today + timedelta(days=30), clock(16), timezone.utc)
        _, issued = self.sales.call("POST", f"{path}/issue", {"expected_revision": 2,
                                                              "valid_until": valid_until.isoformat()})
        self.count("quotations")
        self.count("quotations_open")
        self.count("calculations")
        return issued, calculation

    def projects(self, roles):
        customers, services = roles["customers"], roles["services"]
        earlier, _ = self.calculated("earlier", customers[17], services)
        self.running_project(earlier, roles)
        # An estimate for a project whose customer is not settled yet.
        self.sales.call("POST", f"/v1/sales/quotations/{earlier['id']}/calculation/copy", {
            "quotation_id": self.uuid("quotation", "estimate"),
            "subject": PROJECTS[self.language]["estimate"]}, expect=(201,))
        self.count("calculations")
        issued, calculation = self.calculated("project", customers[19], services)
        # The customer wants a larger control cabinet: the second version is being written.
        path = f"/v1/sales/quotations/{issued['id']}"
        self.sales.call("POST", f"{path}/versions", {"expected_revision": issued["revision"]}, expect=(201,))
        cabinet = calculation["packages"][-1]["costs"]
        cabinet[2] = {**cabinet[2], "quantity": hours(PROJECTS[self.language]["changed"])}
        self.sales.call("PUT", f"{path}/calculation", {"expected_revision": 1, "calculation": calculation})
        self.sales.call("POST", f"{path}/calculation/offer", {"expected_revision": 2,
                                                              "expected_quotation_revision": issued["revision"] + 1})
        self.count("quotation_versions_open")

    def running_project(self, quotation, roles):
        """The customer accepted the earlier project: its first parts are bought for the order, and the
        work on it is recorded (demo_functions.py), so the order shows its costs against the calculation."""
        path = f"/v1/sales/quotations/{quotation['id']}"
        _, accepted = self.sales.call("POST", f"{path}/accept", {"expected_revision": quotation["revision"]})
        self.count("quotations_open", -1)
        _, order = self.sales.call("POST", f"{path}/conversion", {
            "command_id": self.uuid("conversion", "project"), "expected_revision": accepted["revision"],
            "order_id": self.uuid("order", "project"), "delivery_date": self.day(35)}, expect=(201,))
        self.count("sales_orders")
        self.counts["project_order"] = order["id"]
        lines = []
        for sku, worth in zip(roles["order_spares"][3:5], (Decimal(6200), Decimal(2900))):
            price = Decimal(self.articles[sku]["purchase_price"]["amount"])
            lines.append({"sku": sku, "quantity": each(max(1, int(worth / price)))})
        # An owner that does not know which order a free purchase counts for yet refuses the field.
        status, draft = self.procurement.call("POST", "/v1/procurement/order-purchase-orders", {
            "command_id": self.uuid("order-purchase", "project"), "supplier_id": self.ids[roles["machine_supplier"]],
            "for_sales_order_id": order["id"], "lines": lines}, expect=(201, 400, 422))
        if status == 201:
            self.count("purchase_orders")
            self.confirm(self.issue(draft, "project"), "project", 12)

    def order(self, key, customer, lines, delivery_days):
        """An accepted quotation converted into its order, which is confirmed at once."""
        order_id = self.uuid("order", key)
        self.customer_of[key] = customer
        quotation = self.quotation(key, customer, lines, decision="accept")
        path = f"/v1/sales/quotations/{quotation['id']}/conversion"
        _, order = self.sales.call("POST", path, {"command_id": self.uuid("conversion", key),
                                                  "expected_revision": quotation["revision"], "order_id": order_id,
                                                  "delivery_date": self.day(delivery_days)}, expect=(201,))
        self.count("sales_orders")
        return order

    def sales_order(self, order_id):
        return self.sales.call("GET", f"/v1/sales/orders/{order_id}")[1]

    def availability(self, order):
        goods = {line["sku"] for line in order["lines"] if line["quantity"]["unit"] == EACH}

        def known():
            status, body = self.procurement.call(
                "GET", f"/v1/procurement/sales-orders/{order['id']}/availability", expect=(200, 404, 409))
            return status == 200 and goods <= {part["sku"] for part in body["parts"]}
        eventually(known, f"stock reserved for order {order['id']}")

    def buy_for(self, order, key, issue=True, days_ago=0):
        _, created = self.procurement.call("POST", f"/v1/procurement/sales-orders/{order['id']}/purchase-orders",
                                           {"command_id": self.uuid("order-purchase", key)}, expect=(201,))
        if created["unresolved"]:
            raise HistoryError(f"order {key}: no supplier for {created['unresolved']}")
        self.count("purchase_orders", len(created["purchase_orders"]))
        if not issue:
            return created["purchase_orders"]
        return [self.issue(draft, f"{key}-{index}", days_ago) for index, draft in enumerate(created["purchase_orders"])]

    def shippable(self, order_id):
        return self.inventory.call("GET", f"/v1/inventory/sales-orders/{order_id}/shipments")[1]

    def ship(self, order, key, skus, serials=None, units=None, days_ago=0):
        """Ship all of the named articles once they are ready; serial numbers for serial-numbered lines."""
        by_sku = {line["sku"]: line["id"] for line in order["lines"]}
        wanted = {by_sku[sku]: quantity for sku, quantity in skus.items()}

        def ready():
            lines = {line["line_id"]: line for line in self.shippable(order["id"])["lines"]}
            return all(line in lines and int(lines[line]["ready"]["value"]) >= quantity
                       for line, quantity in wanted.items())
        eventually(ready, f"goods ready for order {key}")
        lines = []
        for sku, quantity in skus.items():
            line = {"line_id": by_sku[sku], "quantity": each(quantity)}
            if serials and sku in serials:
                line["serial_numbers"] = serials[sku]
            if units and sku in units:
                line["serials"] = units[sku]
            lines.append(line)
        shipment_id = self.uuid("shipment", key)
        _, shipment = self.inventory.call("POST", f"/v1/inventory/sales-orders/{order['id']}/shipments",
                                          {"command_id": shipment_id, "lines": lines,
                                           **({"shipped_on": self.day(-days_ago)} if days_ago else {})},
                                          expect=(201,))
        self.count("shipments")
        self.count("delivered_units", sum(len(numbers) for numbers in [*(serials or {}).values(),
                                                                       *(units or {}).values()]))
        return shipment_id

    def delivery_abroad(self, code, skus):
        """What a delivery to another EU country needs: the customer's VAT ID and the customs facts of
        the articles. Returns how the goods are billed, or None from an owner that does not know yet."""
        _, partner = self.master.call("GET", f"/v1/partners/{self.ids[code]}")
        profile = partner["profile"]
        details = {key: profile[key] for key in ("contact", "payment_days", "currency", "language") if key in profile}
        country = profile["delivery_address"]["country"]
        self.master.call("POST", f"/v1/partners/{self.ids[code]}/update-details", {
            "expected_revision": partner["revision"], "name": partner["name"],
            "profile_details": {**details, "vat_id": VAT_IDS.get(country, f"{country}123456789")}},
            expect=(200, 204, 400, 422))
        for sku, (tariff_number, weight) in zip(skus, CUSTOMS):
            article = self.article(sku)
            facts = {key: value for key, value in article["commercial"].items()
                     if key in ("kind", "sales_price", "purchase_price", "preferred_supplier")}
            self.master.call("POST", f"/v1/articles/{article['id']}/set-commercial", {
                "expected_revision": article["revision"], **facts, "tariff_number": tariff_number,
                "origin_country": "DE", "net_weight_kg": weight}, expect=(200, 400, 422))
        status, abroad = self.sales.call("GET", f"/v1/sales/customers/{self.ids[code]}/delivery-abroad",
                                         expect=(200, 404, 405))
        return abroad["goods"] if status == 200 and abroad["goods"] != "domestic" else None

    def cash_discount(self, code, percent, days):
        """Agrees a cash discount with a customer; an order takes over what is agreed when it is made."""
        _, partner = self.master.call("GET", f"/v1/partners/{self.ids[code]}")
        details = {key: partner["profile"][key] for key in ("contact", "currency", "language")
                   if key in partner["profile"]}
        status, _ = self.master.call("POST", f"/v1/partners/{self.ids[code]}/update-details", {
            "expected_revision": partner["revision"], "name": partner["name"],
            "profile_details": {**details, "payment_days": 30, "cash_discount": {"percent": percent, "days": days}}},
            expect=(200, 204, 400, 422))
        if status < 300:
            self.count("cash_discounts")

    def invoice(self, order, key, shipment_ids, payment_days=30, percent="19", tax_case=None):
        def recorded():
            current = self.sales_order(order["id"])
            done = {s["shipment_id"] for s in (current.get("fulfillment") or {}).get("shipments", [])}
            return current if set(shipment_ids) <= done else None
        current = eventually(recorded, f"shipments of order {key} in Sales")
        billed = set()
        for shipment in current["fulfillment"]["shipments"]:
            if shipment["shipment_id"] in shipment_ids:
                billed.update(line["line_id"] for line in shipment["lines"])
        _, invoice = self.sales.call("POST", f"/v1/sales/orders/{order['id']}/invoices", {
            "command_id": self.uuid("invoice", key), "expected_revision": current["revision"],
            "shipment_ids": shipment_ids, "payment_days": payment_days,
            "vat_rates": [{"line_id": line, "percent": percent, **({"tax_case": tax_case} if tax_case else {})}
                          for line in sorted(billed)]}, expect=(201,))
        self.count("invoices")
        return invoice

    def pay(self, invoice, key, amount, days_ago, reference):
        self.sales.call("POST", f"/v1/sales/invoices/{invoice['id']}/payments", {
            "command_id": self.uuid("payment", key), "amount": {"amount": amount, "currency": "EUR"},
            "payment_date": self.day(-days_ago), "reference": reference})
        self.count("payments")

    def sales_history(self, roles):
        m, sp, pt = roles["machines"], roles["order_spares"], roles["order_parts"]
        srv, customers = roles["services"], roles["customers"]
        # Quotations that did not become orders: two expire within a week, two were lost, one is a draft,
        # and one open offer of several lines has a price agreed by hand.
        self.quotation("expiring-1", customers[2], [{"sku": m[3], "quantity": each(1)},
                                                     {"sku": sp[3], "quantity": each(2)}], valid_days=3)
        self.quotation("expiring-2", customers[3], [{"sku": pt[1], "quantity": each(50)},
                                                     {"sku": srv[0], "quantity": hours(4)}], valid_days=6)
        self.quotation("lost-1", customers[4], [{"sku": m[2], "quantity": each(1)}], decision="decline")
        self.quotation("lost-2", customers[5], [{"sku": sp[4], "quantity": each(5)}], decision="decline")
        self.quotation("draft-1", customers[6], [{"sku": pt[2], "quantity": each(100)}], decision="draft")
        agreed = self.scaled(self.articles[m[6]]["sales_price"], Decimal("0.92"))
        self.quotation("manual-price", customers[16], [
            {"sku": m[6], "quantity": each(1), "unit_price": agreed},
            {"sku": sp[1], "quantity": each(4)}, {"sku": pt[3], "quantity": each(20)},
            {"sku": srv[1], "quantity": hours(16)}, {"sku": srv[2], "quantity": hours(8)}], valid_days=21)
        self.count("quotations_open", 3)
        self.count("quotations_lost", 2)

        # Twelve orders across the stages, from just confirmed to paid; one at risk because its
        # supplier confirmed too late, one overdue at the supplier, one blocked by a part nobody sells.
        orders = {
            "confirmed": (customers[12], [(m[6], 1), (srv[1], hours(8))], 42),
            "waiting": (customers[7], [(m[1], 1), (sp[0], 2), (srv[2], hours(6))], 28),
            "at-risk": (customers[13], [(m[7], 1), (sp[3], 2)], 12),
            "overdue-supply": (customers[8], [(m[2], 1)], 10),
            "blocked": (customers[14], [(roles["missing"], 2), (sp[4], 1)], 9),
            "received": (customers[15], [(m[3], 1), (sp[5], 2)], 6),
            "partly-shipped": (customers[9], [(sp[1], 4), (pt[0], 50), (m[3], 1)], 21),
            "shipped": (customers[10], [(sp[2], 3), (pt[1], 20)], 7),
            "paid": (customers[0], [(m[0], 1), (sp[0], 2), (srv[1], hours(8))], 5),
            "partly-paid": (customers[11], [(m[4], 2), (pt[2], 100)], 12),
            "billed-in-part": (customers[1], [(sp[5], 6), (m[5], 1)], 30),
            "invoiced": (roles["abroad"], [(sp[2], 2), (pt[3], 30)], 4),
        }
        # The order that is shipped but not billed yet belongs to a customer who may pay early for less.
        self.cash_discount(orders["shipped"][0], "2", 10)
        created = {}
        for key, (customer, lines, days) in orders.items():
            body = [{"sku": sku, "quantity": quantity if isinstance(quantity, dict) else each(quantity)}
                    for sku, quantity in lines]
            created[key] = self.order(key, customer, body, days)
        for order in created.values():
            self.availability(order)
        # Two orders delivered months ago: their machines have a life to look back on.
        delivered = {"paid": 150, "partly-paid": 240}
        bought = {key: self.buy_for(created[key], key, days_ago=delivered.get(key, -40) + 40)
                  for key in ("waiting", "at-risk", "overdue-supply", "received", "partly-shipped", "paid",
                              "partly-paid", "billed-in-part")}
        self.blocked(created["blocked"], "blocked")
        self.confirm(bought["overdue-supply"][0], "overdue-supply", -6)
        self.confirm(bought["at-risk"][0], "at-risk", 18)
        for key in ("partly-shipped", "billed-in-part"):
            self.confirm(bought[key][0], key, 14)
        for key in ("received", "paid", "partly-paid"):
            for index, order in enumerate(bought[key]):
                self.receive(order, f"{key}-{index}", days_ago=delivered.get(key, -5) + 5)

        year = self.today.year
        serial = lambda n: f"PS-{year}-{n:04d}"
        self.ship(created["partly-shipped"], "partly-shipped", {sp[1]: 4, pt[0]: 50})
        self.ship(created["shipped"], "shipped", {sp[2]: 3, pt[1]: 20})
        paid = self.ship(created["paid"], "paid", {m[0]: 1, sp[0]: 2}, {m[0]: [serial(1)]},
                         days_ago=delivered["paid"])
        # Each of these two machines has a numbered drive cabinet with a numbered drive inside.
        machine = self.article(m[4])["current_version"]["id"]
        units = [{"serial_number": serial(n), "version_id": machine,
                  "components": [self.part(sp[3], f"DC-{year}-{n:04d}", [self.part(sp[4], f"DR-{year}-{n:04d}")])]}
                 for n in (2, 3)]
        partly = self.ship(created["partly-paid"], "partly-paid", {m[4]: 2, pt[2]: 100}, units={m[4]: units},
                           days_ago=delivered["partly-paid"])
        first = self.ship(created["billed-in-part"], "billed-in-part", {sp[5]: 6})
        abroad = self.ship(created["invoiced"], "invoiced", {sp[2]: 2, pt[3]: 30})

        invoice = self.invoice(created["paid"], "paid", [paid], payment_days=14)
        self.pay(invoice, "paid", invoice["total"]["amount"], 0, f"{self.text['transfer']} {invoice['invoice_number']}")
        invoice = self.invoice(created["partly-paid"], "partly-paid", [partly])
        self.pay(invoice, "partly-paid", cents(Decimal(invoice["total"]["amount"]) * Decimal("0.3")), 0,
                 f"{self.text['down_payment']} {invoice['invoice_number']}")
        self.pay(invoice, "partly-paid-2", cents(Decimal(invoice["total"]["amount"]) * Decimal("0.2")), 0,
                 f"{self.text['instalment']} {invoice['invoice_number']}")
        # Different payment terms, so the open items fall due on different days: 7 days, and due at once.
        self.invoice(created["billed-in-part"], "billed-in-part", [first], payment_days=7)
        # Delivered to another EU country: no German VAT on the invoice.
        self.invoice(created["invoiced"], "invoiced", [abroad], payment_days=0, percent="0",
                     tax_case=self.delivery_abroad(roles["abroad"], (sp[2], pt[3])))
        self.count("invoices_paid")
        self.count("invoices_partly_paid")
        self.count("invoices_open", 2)

        created.update(self.open_work(roles))

        service = next(line for line in created["paid"]["lines"] if line["sku"] == srv[1])
        self.sales.call("POST", f"/v1/sales/orders/{created['paid']['id']}/service-lines/{service['id']}/done", {})
        # One machine is accepted, one has an agreed warranty that is over, one is being commissioned.
        self.inventory.call("PUT", "/v1/inventory/service-settings", {"expected_revision": 0, "warranty_months": 24})
        accepted = self.service_case(serial(1), 3, due=-62, kind="commissioning")
        self.inventory.call("POST", f"/v1/inventory/instances/{accepted['instance_id']}/changes", {
            "command_id": self.uuid("service", f"{serial(1)}-commissioning"), "expected_revision": 0,
            "kind": "commissioning", "performed_on": self.day(-62), "case_id": accepted["id"],
            "accepted": True,
            "reason": self.text["commissioned"]}, expect=(201,))
        self.count("service_entries")
        self.retrofit(serial(1), sp[0])
        self.service(serial(2), sp[3], sp[4])
        self.service_case(serial(2), 1, due=2, state="in_work")
        self.inventory.call("PUT", f"/v1/inventory/instances/{self.delivered(serial(2))}/warranty",
                            {"warranty_until": self.day(-12)})
        self.service_case(serial(3), 2, due=9)
        self.service_case(serial(3), 3, due=5, kind="commissioning")
        return created

    def open_work(self, roles):
        """Work still to do for the order board and the task lists: a quotation accepted but not yet
        an order, an order whose purchase order is still a draft, and an order whose two machines
        arrived, one of them damaged and not accepted."""
        m, sp, customers = roles["machines"], roles["order_spares"], roles["customers"]
        self.quotation("to-convert", customers[18], [{"sku": m[1], "quantity": each(1)},
                                                     {"sku": sp[2], "quantity": each(2)}], decision="accept")
        self.count("quotations_to_convert")
        created = {}
        for key, customer, sku, quantity, days in (("purchase-drafted", customers[20], m[9], 1, 50),
                                                    ("partly-received", customers[21], m[8], 2, 20)):
            created[key] = self.order(key, customer, [{"sku": sku, "quantity": each(quantity)}], days)
            self.availability(created[key])
        self.buy_for(created["purchase-drafted"], "purchase-drafted", issue=False)
        bought = self.buy_for(created["partly-received"], "partly-received")[0]
        self.confirm(bought, "partly-received", 1)
        self.receive(bought, "partly-received", {m[8]: 1},
                     not_accepted={m[8]: (1, "damaged", "Gehäuse beim Transport eingedrückt")})
        self.count("goods_not_accepted")
        return created

    def blocked(self, order, key):
        """The order's purchase finds no supplier for one part; nothing can be bought for it."""
        status, created = self.procurement.call(
            "POST", f"/v1/procurement/sales-orders/{order['id']}/purchase-orders",
            {"command_id": self.uuid("order-purchase", key)}, expect=(201, 409, 422))
        if status == 201:
            self.count("purchase_orders", len(created["purchase_orders"]))
        self.count("orders_blocked")

    def delivered(self, serial_number):
        """The path of a delivered unit's record."""
        _, found = self.inventory.call("GET", f"/v1/inventory/instances?{urlencode({'serial_number': serial_number})}")
        if len(found["items"]) != 1:
            raise HistoryError(f"delivered unit {serial_number} not found")
        return found["items"][0]["instance_id"]

    def retrofit(self, serial_number, sku):
        self.inventory.call("POST", f"/v1/inventory/instances/{self.delivered(serial_number)}/changes", {
            "command_id": self.uuid("service", serial_number), "expected_revision": 1, "kind": "retrofit",
            "performed_on": self.day(-61),
            "reason": self.text["retrofit"], "installed": [self.part(sku)]}, expect=(201,))
        self.count("service_entries")

    def service_case(self, serial_number, index, due, state="open", kind="fault"):
        """A service case of a delivered machine: what is wrong, who looks after it and until when."""
        problem, contact, assignee = self.text["cases"][index]
        facts = {"problem": problem, "due_on": self.day(due), **({"contact": contact} if contact else {}),
                 **({"assignee": assignee} if assignee else {})}
        _, case = self.inventory.call("POST", "/v1/inventory/service-cases", {
            "id": self.uuid("service-case", f"{serial_number}-{index}"),
            "instance_id": self.delivered(serial_number), "kind": kind, **facts}, expect=(201,))
        if state != "open":
            _, case = self.inventory.call("PUT", f"/v1/inventory/service-cases/{case['id']}", {
                "expected_revision": case["revision"], "state": state, **facts})
        self.count("service_cases")
        return case

    def part(self, sku, serial_number=None, inside=(), **details):
        article = self.article(sku)
        part = {"article_id": article["id"], "version_id": article["current_version"]["id"], "quantity": each(1)}
        if serial_number:
            part["serial_number"] = serial_number
        if inside:
            part["components"] = list(inside)
        if details:
            part["details"] = [{"name": name, "value": value} for name, value in details.items()]
        return part

    def service(self, serial_number, cabinet_sku, drive_sku):
        """An inspection, then a service case: the drive inside the cabinet is replaced by one with a new
        number, which closes the case."""
        changes = f"/v1/inventory/instances/{self.delivered(serial_number)}/changes"
        year = self.today.year
        number = serial_number.rsplit("-", 1)[1]
        cabinet = self.part(cabinet_sku, f"DC-{year}-{number}")
        self.inventory.call("POST", changes, {
            "command_id": self.uuid("service", f"{serial_number}-inspection"), "expected_revision": 0,
            "kind": "inspection", "performed_on": self.day(-96), "reason": self.text["inspection"]},
            expect=(201,))
        case = self.service_case(serial_number, 0, due=0)
        fresh = {**cabinet, "components": [self.part(drive_sku, f"DR-{year}-9{number[1:]}", Firmware="3.2.1")]}
        self.inventory.call("POST", changes, {
            "command_id": self.uuid("service", f"{serial_number}-drive"), "expected_revision": 1,
            "kind": "part_replaced", "performed_on": self.day(-34), "case_id": case["id"],
            "reason": self.text["part_replaced"], "removed": [cabinet], "installed": [fresh],
            "details": self.text["details"]},
            expect=(201,))
        self.count("service_entries", 2)

    # -- supplier invoices -----------------------------------------------------------------------
    def supplier_invoices(self):
        """Suppliers invoice fully received stock purchases, one invoice per order, in each state:
        matched, with a higher price (a deviation), approved, disputed, paid, and approved but overdue."""
        cases = ("matched", "deviation", "approved", "disputed", "paid", "overdue")
        if len(self.invoiceable) < len(cases):
            raise HistoryError("too few received purchase orders for the supplier invoices")
        for index, (case, purchase) in enumerate(zip(cases, self.invoiceable)):
            order = eventually(lambda: (lambda current: current if current["state"] == "received" else None)(
                self.purchase_order(purchase["purchase_order_id"])), "goods receipt in Procurement")
            lines = [(line["sku"], line["name"], line["quantity"]["value"],
                      cents(Decimal(line["unit_price"]["amount"]) * Decimal("1.05") + Decimal("0.01"))
                      if case in ("deviation", "disputed") and n == 0 else line["unit_price"]["amount"],
                      line["unit_price"]["per"]["value"])
                     for n, line in enumerate(order["lines"])]
            number = f"SI-{self.today.year}-{4711 + index}"
            issued, due = (self.day(-40), self.day(-10)) if case == "overdue" else (self.day(-1 - index), self.day(29))
            data = e_invoice("ubl" if index % 2 else "cii", number, issued, due,
                             order["supplier"]["name"], order["purchase_order_number"], lines)
            query = urlencode({"file_name": f"{number}.xml"})
            _, invoice = self.procurement.call("POST", f"/v1/procurement/supplier-invoices?{query}", data,
                                               expect=(200, 201), content_type="application/xml")
            self.count("supplier_invoices")
            path = f"/v1/procurement/supplier-invoices/{invoice['id']}"
            if case in ("approved", "paid", "overdue"):
                _, invoice = self.procurement.call("POST", f"{path}/approval", {
                    "expected_revision": invoice["revision"], "reason": self.text["approve"]})
            if case == "paid":
                self.procurement.call("POST", f"{path}/payment", {
                    "expected_revision": invoice["revision"], "paid_on": self.day(0)})
            if case == "disputed":
                self.procurement.call("POST", f"{path}/dispute", {
                    "expected_revision": invoice["revision"], "reason": self.text["dispute"]})

    # -- bookkeeping -----------------------------------------------------------------------------
    def billing(self, roles, orders):
        """What happens around an invoice: a progress invoice for a machine that is not delivered yet,
        a credit note over a part of an invoice, an invoice without an order and two recurring ones."""
        order = self.sales_order(orders["waiting"]["id"])
        self.sales.call("POST", f"/v1/sales/orders/{order['id']}/invoices", {
            "command_id": self.uuid("invoice", "progress"), "expected_revision": order["revision"],
            "progress": {"percent": "30"}, "payment_days": 14}, expect=(201,))
        self.count("progress_invoices")
        invoice = f"/v1/sales/invoices/{self.uuid('invoice', 'billed-in-part')}"
        line = self.sales.call("GET", f"{invoice}/credits")[1]["creditable"][0]
        self.sales.call("POST", f"{invoice}/credits", {
            "command_id": self.uuid("credit", "billed-in-part"), "reason": self.text["credit"],
            "lines": [{"line_id": line["line_id"],
                       "amount": {"amount": cents(Decimal(line["amount"]["amount"]) / 10), "currency": "EUR"}}]},
            expect=(201,))
        self.count("credit_notes")

        def offer(customer, text, value, unit, amount):
            return {"customer_id": self.ids[roles["customers"][customer]], "lines": [{
                "title": self.text[text], "quantity": {"value": value, "unit": unit},
                "unit_price": {"amount": amount, "currency": "EUR", "per": {"value": "1", "unit": unit}}}]}

        self.sales.call("POST", "/v1/sales/invoices", {
            "command_id": self.uuid("invoice", "direct"), "offer": offer(8, "support", "1.5", "H", "110"),
            "service_period": {"from": self.day(-1), "to": self.day(0)}, "payment_days": 21}, expect=(200, 201))
        self.count("direct_invoices")
        # The maintenance contract is due now and names the machine of its customer, which wants
        # maintenance twice a year; the licence of this month is billed.
        machine = self.delivered(f"PS-{self.today.year}-0001")
        self.inventory.call("PUT", f"/v1/inventory/instances/{machine}/maintenance", {"every_months": 6})
        month = self.today.replace(day=1).isoformat()
        for key, customer, amount, interval, start, covers in (
                ("maintenance", 0, "1800", "year", self.day(-2), [machine]),
                ("licence", 10, "49", "month", month, [])):
            own = {"id": self.uuid("recurring-invoice", key), "title": self.text[key], "interval": interval,
                   "starts_on": start, "for_instance_ids": covers,
                   "offer": offer(customer, key, "1", "LS", amount)}
            self.sales.call("POST", "/v1/sales/recurring-invoices", own, expect=(200, 201))
            self.count("recurring_invoices")
        self.sales.call("POST", f"/v1/sales/recurring-invoices/{own['id']}/invoices", {
            "command_id": self.uuid("invoice", "licence"), "period_from": month, "payment_days": 10},
            expect=(200, 201))

    def exports(self):
        """One export run of this month's customer invoices and one of a month's supplier invoices, as
        handed to the tax advisor."""
        # The month in which the approved supplier invoice was issued, three days ago: in the first days
        # of a month that is the month before.
        first = (self.today - timedelta(days=3)).replace(day=1)
        last = (first + timedelta(days=31)).replace(day=1) - timedelta(days=1)
        period = {"from": first.isoformat(), "to": min(last, self.today).isoformat()}
        # Invoices carry the date on the company's clocks, which after midnight is not yet the UTC day.
        _, items = self.sales.call("GET", "/v1/sales/invoices/open-items")
        day = items["as_of"]
        self.sales.call("POST", "/v1/sales/invoice-exports",
                        {"command_id": self.uuid("export", "sales"), "from": f"{day[:8]}01", "to": day},
                        expect=(200, 201))
        self.procurement.call("POST", "/v1/procurement/supplier-invoice-exports",
                              {"command_id": self.uuid("export", "purchases"), **period}, expect=(200, 201))
        self.count("export_runs", 2)

    def stock_count(self, sku):
        """A count at the shelf finds two pieces fewer than booked."""
        query = urlencode({"sku": sku, "counted": 0})
        _, row = self.inventory.call("GET", f"/v1/inventory/stock-corrections/preview?{query}")
        expected = int(row["expected"]["value"])
        self.inventory.call("POST", "/v1/inventory/stock-corrections", {
            "command_id": self.uuid("count", sku), "sku": sku, "counted": each(max(expected - 2, 0)),
            "expected": each(expected), "reason": self.text["count"]}, expect=(200, 201))
        self.count("stock_corrections")

    # -- documents -------------------------------------------------------------------------------
    def upload(self, key, title, name, data, references):
        declaration = {"command_id": self.uuid("document", key).replace("-", ""), "file_name": name,
                       "media_type": "application/pdf", "size_bytes": len(data),
                       "sha256": sha256(data).hexdigest(),
                       "document": {"title": title, "references": references}}
        _, staged = self.documents.call("POST", "/v1/documents/uploads", declaration, expect=(201,))
        self.documents.call("PUT", f"/v1/documents/uploads/{staged['upload_id']}/content", data,
                            content_type="application/pdf")
        self.documents.call("POST", f"/v1/documents/uploads/{staged['upload_id']}/finalize", expect=(201,))
        self.count("documents")

    def files(self, roles, orders=None):
        """Drawings, a manual, data sheets, a catalogue and a supplier quotation in the company's language."""
        text = self.text
        for sku in roles["machines"][:3]:
            article = self.article(sku)
            self.upload(f"drawing-{sku}", f"{text['drawing']} {sku}", f"{sku}-drawing.pdf",
                        pdf(f"{text['drawing']} {sku}", [article["name"], text["drawing_note"]]),
                        [{"kind": "article", "id": article["id"]}])
        machine = self.article(roles["machines"][0])
        self.upload(f"manual-{machine['sku']}", f"{text['manual']} {machine['name']}", f"{machine['sku']}-manual.pdf",
                    pdf(f"{text['manual']} {machine['name']}", text["manual_lines"]),
                    [{"kind": "article", "id": machine["id"]}])
        for sku in roles["order_parts"][:3]:
            article = self.article(sku)
            self.upload(f"datasheet-{sku}", f"{text['datasheet']} {article['name']}", f"{sku}-datasheet.pdf",
                        pdf(f"{text['datasheet']} {article['name']}", text["datasheet_lines"]),
                        [{"kind": "article", "id": article["id"]}])
        supplier = roles["machine_supplier"]
        self.upload(f"catalog-{supplier}", text["catalog"], f"{supplier}-catalog.pdf",
                    pdf(text["catalog"], text["catalog_lines"]), [{"kind": "partner", "id": self.ids[supplier]}])
        self.upload(f"quotation-{supplier}", f"{text['quotation']} {supplier}", f"{supplier}-quotation.pdf",
                    pdf(f"{text['quotation_title']} ({supplier})", text["quotation_lines"]),
                    [{"kind": "partner", "id": self.ids[supplier]}])
        if orders:
            self.order_files(orders)

    def order_files(self, orders):
        """The customers' own purchase orders, and their drawings for two machines, filed with the
        sales orders, so the order files show the linked documents."""
        text, partners = self.text, {p["code"]: p["name"] for p in self.data["partners"]}
        for index, key in enumerate(("confirmed", "waiting", "at-risk", "partly-shipped",
                                     "partly-received")):
            order = orders[key]
            name = partners[self.customer_of[key]]
            number = f"{'B' if self.language == 'de' else 'PO'}-{48100 + index * 7}"
            lines = [line.format(number=number) for line in text["customer_order_lines"]]
            self.upload(f"customer-order-{key}", f"{text['customer_order']} {name}", f"{number}.pdf",
                        pdf(f"{text['customer_order']} {name}", lines),
                        [{"kind": "sales-order", "id": order["id"]}])
            self.count("documents_linked_to_orders")
        for key in ("confirmed", "at-risk"):
            order = orders[key]
            article = self.article(order["lines"][0]["sku"])
            lines = [line.format(article=article["name"]) for line in text["order_drawing_lines"]]
            name = partners[self.customer_of[key]]
            self.upload(f"order-drawing-{key}", f"{text['order_drawing']} {name}", f"{article['sku']}-{key}.pdf",
                        pdf(f"{text['order_drawing']} {article['sku']}", lines),
                        [{"kind": "article", "id": article["id"]}, {"kind": "sales-order", "id": order["id"]}])
            self.count("documents_linked_to_orders")

    def functions(self, roles):
        """Something to try for each newer function (demo_functions.py)."""
        from demo_functions import Functions
        Functions(self, self.language, roles["customers"][2:6],
                  (roles["machines"][0], roles["order_spares"][3], roles["order_parts"][2]),
                  roles["machine_supplier"], roles["services"][:2]).run()

    # -- all -------------------------------------------------------------------------------------
    def marker(self):
        return self.uuid("order", "invoiced")

    def present(self):
        """"present", "absent" or "partial" (a run stopped half-way)."""
        if self.sales.call("GET", f"/v1/sales/orders/{self.marker()}", expect=(200, 404))[0] == 200:
            return "present"
        first = self.uuid("quotation", "expiring-1")
        if self.sales.call("GET", f"/v1/sales/quotations/{first}", expect=(200, 404))[0] == 200:
            return "partial"
        if self.procurement.call("GET", "/v1/procurement/order-purchase-orders?limit=1")[1]["items"]:
            return "partial"
        return "absent"

    def run(self, roles, placed):
        started = time.monotonic()
        self.master_data(roles)
        # The structure is an extra like the supplier invoices below.
        try:
            import demo_structure
            demo_structure.Structure(self, self.language).run(roles)
        except Exception as error:  # noqa: BLE001 - reported in the summary
            self.counts["structure_error"] = str(error)[:300]
        self.bins(placed)
        self.price_history(roles)
        self.slow_movers(roles)
        self.purchase_states(roles)
        orders = self.sales_history(roles)
        # The bills of materials come after the past orders: those bought their machine as a whole,
        # and what has a released one is built, not bought.
        if self.manufacturing is not None:
            try:
                import demo_structure
                demo_structure.Structure(self, self.language, self.manufacturing).boms(roles)
            except Exception as error:  # noqa: BLE001 - reported in the summary
                self.counts["structure_error"] = str(error)[:300]
        self.release_version(roles["machines"][0], self.text["machine_version"])
        try:
            import demo_structure
            demo_structure.Structure(self, self.language).spare_only(roles["machines"][0])
        except Exception as error:  # noqa: BLE001 - reported in the summary
            self.counts["spare_only_error"] = str(error)[:300]
        self.change_sales_prices([roles["order_spares"][0], roles["order_spares"][1], roles["order_parts"][0],
                                  roles["machines"][0], roles["machines"][1]])
        # Extras: a company without the permission, or an owner that refuses one, still gets the rest.
        for name, step in (("projects", lambda: self.projects(roles)),
                           ("supplier_invoices", self.supplier_invoices),
                           ("stock_count", lambda: self.stock_count(roles["minimum_above"][0])),
                           ("billing", lambda: self.billing(roles, orders)),
                           ("exports", self.exports),
                           ("functions", lambda: self.functions(roles))):
            try:
                step()
            except Exception as error:  # noqa: BLE001 - reported in the summary
                self.counts[f"{name}_error"] = str(error)[:300]
        if self.documents is not None:
            # The files are an extra: a Documents problem leaves the rest of the demo standing.
            try:
                self.files(roles, orders)
            except Exception as error:  # noqa: BLE001 - reported in the summary
                self.counts["documents_error"] = str(error)[:300]
        self.counts["seconds"] = round(time.monotonic() - started, 1)
        return {"orders": {key: order["id"] for key, order in orders.items()}, **self.counts}

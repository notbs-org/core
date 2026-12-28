"""Article structure for the machine-builder demos: units, classes, lifecycle and bills of materials.

demo_history.py calls this before the business history. Everything comes from the profile's fixed
data, so every run produces the same records, in the company's language:

- units beyond pieces and hours: metres, kilograms, litres and a box of 100 that screws are bought in;
- nine classes (motors, sensors, valves, screws, cables and others) with attributes such as power, voltage,
  size and length filled in;
- an article phased out with a preferred successor and one blocked, and a version that only remains
  for spare parts;
- with Manufacturing: a machine with a four-level bill of materials (machine, assemblies, a drive
  module and a gearbox unit, bought parts), parts used in several assemblies, a second released
  version with a part replaced and a quantity changed, and a draft of the next version; the control
  cabinet takes cable in metres and the gearbox unit grease in kilograms;
- two more machine families, a pick-and-place cell and a palletizer, of 30 to 40 positions on four
  levels with a released reference each, shared assemblies and parts, parts without a preferred
  supplier or stock, a deviating draft each and a draft that came through the BOM import with a CAD
  revision and a drawing number; assembly to order is switched on.
"""
import re
from decimal import Decimal
from urllib.parse import urlencode
from uuid import NAMESPACE_URL, uuid5

from demo_history import canonical

TEXTS = {
    "en": {
        "cable": "Control cable LiYY 7x0.75, by the metre", "profile": "Aluminium profile 40x40, by the metre",
        "oil": "Gear oil ISO VG 220", "grease": "Bearing grease", "screws": "Socket head screw M6x20 8.8, box of 100",
        "frame": "Machine frame assembly", "drive_unit": "Drive unit", "cabinet": "Control cabinet",
        "guard": "Safety guard", "drive_module": "Drive module", "gearbox": "Gearbox unit",
        "motors": ("Motors", "Electric motor", ["Drive", "Servo motor"]),
        "sensors": ("Sensors", "Sensor", ["Proximity switch", "Light sensor"]),
        "cylinders": ("Cylinders", "Pneumatic cylinder", ["Actuator"]),
        "valves": ("Valves", "Solenoid valve", ["Directional valve"]),
        "gearboxes": ("Gearboxes", "Gearbox", ["Reducer"]),
        "guides": ("Linear guides", "Linear guide", ["Guide rail", "Guide carriage"]),
        "screws_class": ("Screws", "Screw", ["Bolt"]),
        "cables": ("Cables", "Control cable", ["Wire"]),
        "supplies": ("Power supplies", "Power supply", ["Power pack"]),
        "services": ("Engineering and services", "Service", ["Engineering", "Work"]),
        "field": "Field", "place": "Place", "software": "Software",
        "power": "Rated power", "voltage": "Rated voltage", "size": "Size", "function": "Function",
        "port": "Port", "ratio": "Ratio", "length": "Length", "current": "Rated current", "cores": "Cores",
        "phase_out": "Successor with the same fit, lower price", "successor": "Same fit, mounting unchanged",
        "blocked": "Quality hold: batch under investigation", "spare_only": "Kept for installed machines",
        "draft": "Lighter frame for the next series",
        "pick": "Pick-and-place cell PPC 600", "palletizer": "Palletizer PAL 1200",
        "handling": "Handling module", "x_axis": "Linear axis X", "gripper": "Gripper unit",
        "safety": "Safety package", "pneumatics": "Pneumatic supply", "column": "Lifting column",
        "layer": "Layer gripper", "conveyor": "Pallet conveyor",
        "hose": "Pneumatic hose PU 8x1.25, roll of 50 m", "chain": "Conveyor chain 1/2 inch, 5 m",
        "tower": "Signal tower LED, 3 tiers", "chain_new": "Conveyor chain 5/8 inch, 5 m, reinforced",
    },
    "de": {
        "cable": "Steuerleitung LiYY 7x0,75, Meterware", "profile": "Aluminium-Strebenprofil 40x40, Meterware",
        "oil": "Getriebeöl ISO VG 220", "grease": "Wälzlagerfett",
        "screws": "Zylinderschraube M6x20 8.8, Karton zu 100",
        "frame": "Gestellbaugruppe", "drive_unit": "Antriebseinheit", "cabinet": "Schaltschrank",
        "guard": "Schutzeinrichtung", "drive_module": "Antriebsmodul", "gearbox": "Getriebeeinheit",
        "motors": ("Motoren", "Elektromotor", ["Antrieb", "Servomotor"]),
        "sensors": ("Sensoren", "Sensor", ["Näherungsschalter", "Lichttaster"]),
        "cylinders": ("Zylinder", "Pneumatikzylinder", ["Aktor"]),
        "valves": ("Ventile", "Magnetventil", ["Wegeventil"]),
        "gearboxes": ("Getriebe", "Getriebe", ["Untersetzung"]),
        "guides": ("Linearführungen", "Linearführung", ["Profilschiene", "Führungswagen"]),
        "screws_class": ("Schrauben", "Schraube", ["Zylinderschraube"]),
        "cables": ("Leitungen", "Steuerleitung", ["Kabel"]),
        "supplies": ("Netzteile", "Netzteil", ["Stromversorgung"]),
        "services": ("Engineering und Dienstleistung", "Dienstleistung", ["Engineering", "Arbeit"]),
        "field": "Fachgebiet", "place": "Einsatzort", "software": "Software",
        "power": "Nennleistung", "voltage": "Nennspannung", "size": "Baugröße", "function": "Funktion",
        "port": "Anschluss", "ratio": "Übersetzung", "length": "Länge", "current": "Nennstrom", "cores": "Adern",
        "phase_out": "Nachfolger mit gleicher Passung, günstiger", "successor": "Gleiche Passung, Anbau unverändert",
        "blocked": "Qualitätssperre: Charge wird geprüft", "spare_only": "Nur noch für ausgelieferte Maschinen",
        "draft": "Leichteres Gestell für die nächste Serie",
        "pick": "Pick-and-Place-Zelle PPZ 600", "palletizer": "Palettierer PAL 1200",
        "handling": "Handlingmodul", "x_axis": "Linearachse X", "gripper": "Greifereinheit",
        "safety": "Sicherheitspaket", "pneumatics": "Pneumatikversorgung", "column": "Hubsäule",
        "layer": "Lagengreifer", "conveyor": "Palettenförderer",
        "hose": "Pneumatikschlauch PU 8x1,25, Rolle 50 m", "chain": "Förderkette 1/2 Zoll, 5 m",
        "tower": "Signalsäule LED, 3-stufig", "chain_new": "Förderkette 5/8 Zoll, 5 m, verstärkt",
    },
}
# Codes are the same in both languages; units are registered once per company.
UNITS = ("M", "KG", "L", "BOX", "KW", "V", "A", "MM")
# What a class says about its articles: the attribute's unit (None is text) and, per class, where the
# article name holds the value; a plain text is the value of every article.
ATTRIBUTES = {"power": "KW", "voltage": "V", "current": "A", "length": "MM", "size": None, "function": None,
              "port": None, "ratio": None, "cores": None, "field": None, "place": None, "software": None}
NUMBER = r"\d+(?:[.,]\d+)?"
# A service's name does not say these: its field, where it is done and with which software.
SERVICE_FACTS = {
    "Montage vor Ort": ("Mechanik", "Beim Kunden", ""), "Inbetriebnahme": ("Automatisierung", "Beim Kunden", "TIA Portal"),
    "Bedienerschulung": ("Schulung", "Beim Kunden", ""), "Elektrokonstruktion": ("Elektrotechnik", "Im Haus", "EPLAN"),
    "SPS-Programmierung": ("Automatisierung", "Im Haus", "TIA Portal"),
    "Installation on site": ("Mechanics", "At the customer", ""),
    "Commissioning": ("Automation", "At the customer", "TIA Portal"),
    "Operator training": ("Training", "At the customer", ""),
    "Electrical design": ("Electrical engineering", "In-house", "EPLAN"),
    "PLC programming": ("Automation", "In-house", "TIA Portal"),
}
CLASSES = {
    "motors": {"families": ("Servo motor", "Three-phase motor", "Servoantrieb", "Drehstrommotor", "Getriebemotor"),
               "power": rf"({NUMBER}) kW", "voltage": "400"},
    "sensors": {"families": ("Inductive sensor", "Photoelectric sensor", "Induktiver Näherungsschalter", "Lichttaster"),
                "size": r"\b(M\d+)\b", "voltage": "24"},
    "cylinders": {"families": ("Pneumatic cylinder", "Compact cylinder", "Pneumatikzylinder", "Kompaktzylinder"),
                  "size": rf"({NUMBER})"},
    "valves": {"families": ("Solenoid valve", "Magnetventil"), "function": r"\b(\d/\d)\b", "port": r"\b(G\d/\d)\b",
               "voltage": "24"},
    "gearboxes": {"families": ("Planetary gearbox", "Worm gearbox", "Planetengetriebe", "Schneckengetriebe"),
                  "size": rf"({NUMBER})", "ratio": r"i=(\d+)"},
    "guides": {"families": ("Linear guide rail", "Guide carriage size", "Profilschiene", "Führungswagen"),
               "size": rf"({NUMBER})", "length": r"\bL(\d+) mm"},
    "screws_class": {"families": ("Socket head screw", "Zylinderschraube"), "size": r"\b(M\d+)", "length": r"x(\d+)\b"},
    "cables": {"families": ("Control cable", "Steuerleitung"), "cores": r"\b(\d+)[Gx]\d"},
    "services": {"families": tuple(SERVICE_FACTS), "field": 0, "place": 1, "software": 2},
    "supplies": {"families": ("Power supply", "Netzteil"), "voltage": rf"({NUMBER}) V", "current": rf"({NUMBER}) A"},
}
BOMS = "/v1/manufacturing/boms"
IMPORT = "/v1/manufacturing/boms:import"
SETTINGS = "/v1/manufacturing/settings"


class Structure:
    def __init__(self, history, language, manufacturing=None):
        self.history, self.master, self.text = history, history.master, TEXTS[language]
        self.manufacturing = manufacturing
        self.language = language
        self.versions = {}  # The released versions of each assembly, oldest first.

    def uuid(self, kind, key):
        return str(uuid5(NAMESPACE_URL, f"https://notbs.org/seed/{self.history.profile}/structure/{kind}/{key}"))

    def article(self, sku, name=None):
        """The article, registered first when it is new to the company."""
        status, found = self.master.call("GET", f"/v1/articles:find-by-sku?{urlencode({'sku': sku})}",
                                         expect=(200, 404))
        if status == 200:
            return found
        self.master.call("POST", "/v1/articles:register", {"sku": sku, "name": name}, expect=(201, 409))
        self.history.count("structure_articles")
        return self.master.call("GET", f"/v1/articles:find-by-sku?{urlencode({'sku': sku})}")[1]

    # -- units -----------------------------------------------------------------------------------
    def units(self, roles):
        for code in UNITS:
            self.master.call("POST", "/v1/units:register", {"code": code}, expect=(201, 409))
        supplier = self.history.ids[roles["machine_supplier"]]
        by_unit = (("PRT-3901", "cable", "M", "0.1", Decimal("1.9")), ("PRT-3902", "profile", "M", "0.1", Decimal("8.4")),
                   ("PRT-3903", "oil", "L", "1", Decimal("6.2")), ("PRT-3904", "grease", "KG", "0.1", Decimal("14.5")))
        for sku, key, unit, increment, cost in by_unit:
            article = self.article(sku, self.text[key])
            self.master.call("POST", f"/v1/articles/{article['id']}/unit-roles", {
                "expected_revision": 0, "stock": {"unit": unit, "increment": increment}}, expect=(201, 409))
            self.commercial(sku, cost, unit, supplier)
            self.history.count("articles_by_unit")
        # Screws are kept in pieces and bought in boxes of 100.
        article = self.article("PRT-3905", self.text["screws"])
        _, rule = self.master.call("POST", f"/v1/articles/{article['id']}/purchase-pack-rule", {
            "expected_revision": 0, "purchase_unit": "BOX", "purchase_scale": 0,
            "stock_per_purchase": {"unit": "EA", "value": "100"}, "stock_scale": 0}, expect=(201, 409))
        if rule and "revision" in rule:
            self.master.call("POST", f"/v1/articles/{article['id']}/unit-roles", {
                "expected_revision": 0, "stock": {"unit": "EA", "increment": "1"},
                "purchase": {"pack_rule_revision": rule["revision"], "increment": "1"}}, expect=(201, 409))
        self.commercial("PRT-3905", Decimal("0.09"), "EA", supplier)
        self.history.count("articles_by_unit")

    def commercial(self, sku, cost, unit, supplier):
        """A bought part's prices; without a supplier it has no preferred supplier."""
        article = self.article(sku)
        price = lambda value: {"amount": canonical(value), "currency": "EUR", "per": {"value": "1", "unit": unit}}
        self.master.call("POST", f"/v1/articles/{article['id']}/set-commercial", {
            "expected_revision": article["revision"], "kind": "bought_in_part", "purchase_price": price(cost),
            "sales_price": price(cost * Decimal("1.4")),
            **({"preferred_supplier": {"partner_id": supplier, "lead_time_days": 5}} if supplier else {})})

    # -- classes ---------------------------------------------------------------------------------
    def classes(self):
        """The article classes; their attributes filled from the article names."""
        text = self.text
        other = "en" if self.language == "de" else "de"
        names = TEXTS[other]
        ids = {key: self.uuid("attribute", key) for key in ATTRIBUTES}
        for key, unit in ATTRIBUTES.items():
            self.master.call("PUT", f"/v1/classification/attributes/{ids[key]}", {
                "name": text[key], "constraint": {"type": "decimal", "unit": unit} if unit else {"type": "text"},
                "localizations": {self.language: {"label": text[key]}, other: {"label": names[key]}}},
                expect=(201, 409))
        for key, rule in CLASSES.items():
            wanted = {attribute: pattern for attribute, pattern in rule.items() if attribute != "families"}
            label, singular, synonyms = text[key]
            class_id = self.uuid("class", key)
            _, other_singular, other_synonyms = names[key]
            self.master.call("PUT", f"/v1/classification/classes/{class_id}/revisions/1", {
                "name": label, "attributes": [{"attribute_id": ids[a], "required": False} for a in wanted],
                "localizations": {self.language: {"label": singular, "synonyms": synonyms},
                                  other: {"label": other_singular, "synonyms": other_synonyms}}},
                expect=(201, 409))
            self.history.count("classes")
            members = [a for a in self.history.data["articles"] if a["name"].startswith(rule["families"])][:12]
            for item in members:
                values = []
                for attribute, pattern in wanted.items():
                    if isinstance(pattern, int):
                        value = SERVICE_FACTS[item["name"]][pattern]
                    else:
                        found = re.search(pattern, item["name"]) if "(" in pattern else None
                        value = found.group(1) if found else None if "(" in pattern else pattern
                    if not value:
                        continue
                    unit = ATTRIBUTES[attribute]
                    values.append({"attribute_id": ids[attribute], "nominal": {
                        "type": "decimal", "value": value.replace(",", "."), "unit": unit}
                        if unit else {"type": "text", "value": value}})
                article = self.article(item["sku"])
                self.master.call("PUT", f"/v1/articles/{article['id']}/classification/revisions/1", {
                    "class_id": class_id, "class_revision": 1, "values": values}, expect=(201, 409))
                self.history.count("classified_articles")

    # -- lifecycle -------------------------------------------------------------------------------
    def lifecycle(self, roles):
        """One part phased out with its successor, one blocked, one machine version only for spares."""
        old, new, held = (self.article(sku) for sku in roles["lifecycle"])
        self.master.call("PUT", f"/v1/articles/{old['id']}/substitutions/{new['id']}", {
            "expected_revision": 0, "status": "approved", "preferred": True, "reason": self.text["successor"]},
            expect=(201, 409))
        self.master.call("POST", f"/v1/articles/{old['id']}/change-lifecycle", {
            "expected_revision": old["revision"], "lifecycle": "phase_out", "reason": self.text["phase_out"]},
            expect=(200, 409))
        self.master.call("POST", f"/v1/articles/{held['id']}/change-lifecycle", {
            "expected_revision": held["revision"], "lifecycle": "blocked", "reason": self.text["blocked"]},
            expect=(200, 409))
        self.history.count("lifecycle_changes", 2)

    def spare_only(self, sku):
        """The machine's first version, superseded by v1.1, stays only for spare parts."""
        article = self.article(sku)
        versions = self.master.call("GET", f"/v1/articles/{article['id']}/versions")[1]["items"]
        first = next(v for v in versions if v["state"] == "released" and v["id"] != versions[0]["id"])
        self.master.call("POST", f"/v1/articles/{article['id']}/versions/{first['id']}/change-lifecycle", {
            "expected_revision": first["revision"], "state": "spare_parts_only", "reason": self.text["spare_only"]})
        self.history.count("versions_spare_parts_only")

    # -- bills of materials ----------------------------------------------------------------------
    def bom(self, sku, lines, release=True):
        """A bill of materials released as the article's version, or left as its draft. The first one
        takes the article's version, a later one replaces the one before; an assembly in the lines is
        meant in its newest version."""
        found = self.manufacturing.call("GET", f"{BOMS}?sku={sku}&status=all&limit=100")[1]["items"]
        released = [row["revision"] for row in found if row["status"] == "released"]
        labels = self.versions.setdefault(sku, [])
        if len(released) > len(labels) if release else len(found) > len(released):
            if release:
                labels.append(released[len(labels)])
            return
        body = {"sku": sku, "lines": [
            {"sku": part, **(amount if isinstance(amount, dict) else {"pieces": amount}),
             **({"revision": self.versions[part][-1]} if part in self.versions else {})}
            for part, amount in lines]}
        _, draft = self.manufacturing.call("POST", BOMS, body, expect=(201,))
        if release:
            answer = {"replaces_previous": True} if labels else {}
            _, done = self.manufacturing.call("POST", f"{BOMS}/{sku}/draft/release",
                                              {"expected_version": draft["version"], **answer})
            labels.append(done["revision"])
        self.history.count("bom_revisions")

    def boms(self, roles):
        """Machine -> frame, drive unit, control cabinet, safety guard -> drive module, gearbox unit ->
        bought parts; screws and a sensor are used in several assemblies."""
        parts = roles["bom_parts"]
        motor, drive, gearbox, coupling, sensor, valve, plc, profile, panel, screw = parts
        machine = roles["machines"][0]
        assemblies = {}
        for index, key in enumerate(("frame", "drive_unit", "cabinet", "guard", "drive_module", "gearbox")):
            sku = f"BG-{4001 + index}"
            self.article(sku, self.text[key])
            assemblies[key] = sku
        a = assemblies
        # The machine's own assemblies are bought ready-made: an assembly order of the machine
        # reserves them, and the purchase proposal orders the missing ones from this supplier.
        supplier = self.history.ids[roles["machine_supplier"]]
        for key, cost in (("frame", "1450"), ("drive_unit", "2380"), ("cabinet", "1960"), ("guard", "640")):
            self.commercial(a[key], Decimal(cost), "EA", supplier)
        self.bom(a["drive_module"], [(motor, 1), (drive, 1), (screw, 8)])
        measured = lambda value, unit: {"quantity": {"value": value, "unit": unit}}
        self.bom(a["gearbox"], [(gearbox, 1), (coupling, 1), (screw, 4), ("PRT-3904", measured("0.25", "KG"))])
        self.bom(a["drive_unit"], [(a["drive_module"], 1), (a["gearbox"], 1)])
        self.bom(a["frame"], [(profile, 6), (screw, 24)])
        self.bom(a["cabinet"], [(plc, 1), (sensor, 2), ("PRT-3901", measured("12.5", "M"))])
        self.bom(a["guard"], [(panel, 4), (sensor, 1), (screw, 16)])
        self.bom(machine, [(a["frame"], 1), (a["drive_unit"], 2), (a["cabinet"], 1),
                                (a["guard"], 1), (valve, 2)])
        # Version 1.1 of the frame has two more profiles.
        self.bom(a["frame"], [(profile, 8), (screw, 32)])
        # Version 1.1 of the machine has the valve's successor, wires the cabinet with a control cable and
        # fixes the guard with M6 screws; the plausibility check compares the next version with it.
        successor, cable, screws = roles["lifecycle"][1], roles["bom_cable"], "PRT-3905"
        self.bom(machine, [(a["frame"], 1), (a["drive_unit"], 2), (a["cabinet"], 1),
                                (a["guard"], 1), (successor, 2), (cable, 1), (screws, 40)])
        self.manufacturing.call("PUT", f"{BOMS}/{machine}/{self.versions[machine][-1]}/reference", {})
        # The draft deviates as a hurried copy would: the cable forgotten, the screws doubled and
        # another valve at a quite different price.
        self.bom(machine, [(a["frame"], 1), (a["drive_unit"], 2), (a["cabinet"], 1),
                                (a["guard"], 1), (roles["bom_valve"], 2), (screws, 80)],
                 release=False)
        self.bom(a["frame"], [(profile, 6), (screw, 24)], release=False)
        self.families(roles, a)
        self.master.call("POST", f"/v1/articles/{self.article(a['frame'])['id']}/versions",
                         {"reason": self.text["draft"]}, expect=(201, 409))
        # The machine is assembled to order: the company switches assembly on.
        _, settings = self.manufacturing.call("GET", SETTINGS)
        if not settings["assembly"]:
            self.manufacturing.call("PUT", SETTINGS, {"expected_revision": settings["revision"], "assembly": True})

    def families(self, roles, a):
        """Two more machine families of 30 to 40 positions on four levels, each with a released reference
        and a draft that deviates differently. They share assemblies with the first machine and with each
        other (control cabinet, drive module, gearbox unit, gripper unit, safety package) and many parts,
        so where-used shows several parents. A third draft comes through the BOM import with a CAD revision
        and a drawing number."""
        p, text = roles["bom_families"], self.text
        supplier = self.history.ids[roles["machine_supplier"]]
        # Parts of our own: a hose without a preferred supplier, a chain and a signal tower not in stock.
        own = {"hose": ("PRT-3911", Decimal("68.5"), None), "chain": ("PRT-3912", Decimal("142"), supplier),
               "tower": ("PRT-3913", Decimal("96.4"), supplier)}
        for key, (sku, cost, by) in own.items():
            self.article(sku, text[key])
            self.commercial(sku, cost, "EA", by)
        hose, chain, tower = (own[key][0] for key in ("hose", "chain", "tower"))
        screws = "PRT-3905"
        b = {}
        for index, key in enumerate(("handling", "x_axis", "gripper", "safety", "pneumatics", "column", "layer",
                                     "conveyor")):
            b[key] = f"BG-{4011 + index}"
            self.article(b[key], text[key])
        machines = {"pick": "MCH-1901", "palletizer": "MCH-1902"}
        for key, sku in machines.items():
            self.article(sku, text[key])
        # Leaves first: a released version can only use released assemblies.
        self.bom(b["x_axis"], [(p["axis"], 1), (p["servo"], 1), (p["coupling"], 1),
                                    (p["chain"], 1), (screws, 12)])
        self.bom(b["gripper"], [(p["compact"], 2), (p["valve"], 1), (p["sensor"], 2),
                                     (p["damper"], 2), (screws, 8)])
        self.bom(b["handling"], [(b["x_axis"], 1), (b["gripper"], 1), (p["rail"], 2),
                                      (p["carriage"], 4)])
        self.bom(b["safety"], [(p["curtain"], 2), (p["fence"], 6), (screws, 24)])
        self.bom(b["pneumatics"], [(p["service"], 1), (p["island"], 1), (p["pressure"], 1),
                                        (hose, 1)])
        self.bom(b["column"], [(a["gearbox"], 1), (p["screw"], 1), (p["rail"], 2),
                                    (p["carriage"], 4), (p["servo"], 1), (p["encoder"], 1)])
        self.bom(b["layer"], [(b["gripper"], 2), (p["cylinder"], 4), (p["light"], 2),
                                   (p["cover"], 2)])
        conveyor = [(p["worm"], 2), (p["pulley"], 4), (chain, 2), (p["sensor"], 4),
                    (screws, 40)]
        self.bom(b["conveyor"], conveyor)
        pick = [(b["handling"], 1), (a["drive_module"], 1), (a["cabinet"], 1), (b["safety"], 1),
                (b["pneumatics"], 1), (p["hmi"], 1), (p["foot"], 4), (p["frame"], 1)]
        self.bom(machines["pick"], pick)
        palletizer = [(b["column"], 1), (b["layer"], 1), (b["conveyor"], 1), (a["cabinet"], 1),
                      (b["safety"], 1), (p["foot"], 6), (screws, 60), (p["supply"], 1),
                      (p["cable"], 2)]
        self.bom(machines["palletizer"], palletizer)
        for sku in machines.values():
            self.manufacturing.call("PUT", f"{BOMS}/{sku}/{self.versions[sku][-1]}/reference", {}, expect=(200, 409))
            self.history.count("bom_references")
        # The cell's draft forgets the touch panel and adds a signal tower.
        self.bom(machines["pick"], [line for line in pick if line[0] != p["hmi"]] + [(tower, 1)],
                 release=False)
        self.imported(machines["palletizer"], b, palletizer, conveyor, chain, (p["supply"], p["supply_dear"]))

    def imported(self, machine, b, palletizer, conveyor, chain, supplies):
        """The palletizer's next version as a CAD system sends it: the pallet conveyor with a reinforced
        chain that the import registers with its purchase price and no preferred supplier, a zero too many
        on the screws and a much dearer power supply."""
        names = {sku: item["name"] for sku, item in self.history.articles.items()}
        text = self.text
        names.update({"PRT-3905": text["screws"], chain: text["chain"], machine: text["palletizer"]})
        names.update({sku: text[key] for key, sku in b.items()})
        names["BG-4003"] = text["cabinet"]

        def node(sku, pieces, **extra):
            return {"sku": sku, "name": names[sku], "quantity": str(pieces), "unit": "EA", **extra}
        reinforced = {"sku": "PRT-3914", "name": text["chain_new"], "quantity": "2", "unit": "EA",
                      "purchase_price": {"amount": "189", "currency": "EUR"}}
        belt = [node(sku, pieces) for sku, pieces in conveyor if sku != chain] + [reinforced]
        supply, dearer = supplies
        changed = {"PRT-3905": ("PRT-3905", 600), supply: (dearer, 1)}
        components = [node(b["conveyor"], 1, cad_revision="B.1", drawing_number="ZN-4018-B", components=belt)
                      if sku == b["conveyor"] else node(*changed.get(sku, (sku, pieces)))
                      for sku, pieces in palletizer]
        body = {"sku": machine, "name": names[machine], "cad_revision": "C.1",
                "drawing_number": "ZN-1902-000", "components": components}
        self.manufacturing.call("POST", IMPORT, body, expect=(200, 201, 409),
                                headers={"Idempotency-Key": f"seed-{self.history.profile}-{machine}-C"})
        self.history.count("bom_imports")

    def run(self, roles):
        self.units(roles)
        self.classes()
        self.lifecycle(roles)

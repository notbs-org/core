"""Article structure for the machine-builder demos: units, classes, lifecycle and bills of materials.

demo_history.py calls this before the business history. Everything comes from the profile's fixed
data, so every run produces the same records, in the company's language:

- units beyond pieces and hours: metres, kilograms, litres and a box of 100 that screws are bought in;
- classes with attributes (power, voltage, size) filled for motors, sensors and cylinders;
- an article phased out with a preferred successor and one blocked, and a version that only remains
  for spare parts;
- with Manufacturing: a machine with a four-level bill of materials (machine, assemblies, a drive
  module and a gearbox unit, bought parts), parts used in several assemblies, a second released
  revision with a part replaced and a quantity changed, and a draft revision of an assembly;
  assembly to order is switched on.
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
        "power": "Rated power", "voltage": "Rated voltage", "size": "Size",
        "phase_out": "Successor with the same fit, lower price", "successor": "Same fit, mounting unchanged",
        "blocked": "Quality hold: batch under investigation", "spare_only": "Kept for installed machines",
        "draft": "Lighter frame for the next series",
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
        "power": "Nennleistung", "voltage": "Nennspannung", "size": "Baugröße",
        "phase_out": "Nachfolger mit gleicher Passung, günstiger", "successor": "Gleiche Passung, Anbau unverändert",
        "blocked": "Qualitätssperre: Charge wird geprüft", "spare_only": "Nur noch für ausgelieferte Maschinen",
        "draft": "Leichteres Gestell für die nächste Serie",
    },
}
# Codes are the same in both languages; units are registered once per company.
UNITS = ("M", "KG", "L", "BOX", "KW", "V")
BOMS = "/v1/manufacturing/boms"
SETTINGS = "/v1/manufacturing/settings"


def number(text):
    """The first decimal number in a name, with a decimal comma or point."""
    found = re.search(r"\d+(?:[.,]\d+)?", text)
    return found.group(0).replace(",", ".") if found else None


class Structure:
    def __init__(self, history, language, manufacturing=None):
        self.history, self.master, self.text = history, history.master, TEXTS[language]
        self.manufacturing = manufacturing
        self.language = language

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
        article = self.article(sku)
        price = lambda value: {"amount": canonical(value), "currency": "EUR", "per": {"value": "1", "unit": unit}}
        self.master.call("POST", f"/v1/articles/{article['id']}/set-commercial", {
            "expected_revision": article["revision"], "kind": "bought_in_part", "purchase_price": price(cost),
            "sales_price": price(cost * Decimal("1.4")),
            "preferred_supplier": {"partner_id": supplier, "lead_time_days": 5}})

    # -- classes ---------------------------------------------------------------------------------
    def classes(self):
        """Motors, sensors and cylinders as classes; their attributes filled from the article names."""
        text = self.text
        other = "en" if self.language == "de" else "de"
        names = TEXTS[other]
        attributes = {
            "power": {"name": text["power"], "constraint": {"type": "decimal", "unit": "KW"}},
            "voltage": {"name": text["voltage"], "constraint": {"type": "decimal", "unit": "V"}},
            "size": {"name": text["size"], "constraint": {"type": "text"}},
        }
        ids = {key: self.uuid("attribute", key) for key in attributes}
        for key, definition in attributes.items():
            self.master.call("PUT", f"/v1/classification/attributes/{ids[key]}", {
                **definition, "localizations": {self.language: {"label": text[key]}, other: {"label": names[key]}}},
                expect=(201, 409))
        slots = {"motors": ("power", "voltage"), "sensors": ("size", "voltage"), "cylinders": ("size",)}
        # Article name families of each class, in both languages' word lists.
        families = {"motors": ("Servo motor", "Three-phase motor", "Servoantrieb", "Drehstrommotor", "Getriebemotor"),
                    "sensors": ("Inductive sensor", "Photoelectric sensor", "Induktiver Näherungsschalter",
                                "Lichttaster"),
                    "cylinders": ("Pneumatic cylinder", "Compact cylinder", "Pneumatikzylinder", "Kompaktzylinder")}
        articles = self.history.data["articles"]
        for key, attribute_keys in slots.items():
            label, singular, synonyms = text[key]
            class_id = self.uuid("class", key)
            other_label, other_singular, other_synonyms = names[key]
            self.master.call("PUT", f"/v1/classification/classes/{class_id}/revisions/1", {
                "name": label, "attributes": [{"attribute_id": ids[a], "required": False} for a in attribute_keys],
                "localizations": {self.language: {"label": singular, "synonyms": synonyms},
                                  other: {"label": other_singular, "synonyms": other_synonyms}}},
                expect=(201, 409))
            self.history.count("classes")
            members = [a for a in articles if any(a["name"].startswith(f) for f in families[key])][:8]
            for item in members:
                values = []
                for attribute in attribute_keys:
                    if attribute == "power":
                        power = number(item["name"])
                        if power and "kW" in item["name"]:
                            values.append({"attribute_id": ids["power"],
                                           "nominal": {"type": "decimal", "value": power, "unit": "KW"}})
                    elif attribute == "voltage":
                        values.append({"attribute_id": ids["voltage"],
                                       "nominal": {"type": "decimal", "value": "400" if key == "motors" else "24",
                                                   "unit": "V"}})
                    else:
                        thread = re.search(r"\bM\d+\b", item["name"])
                        size = number(item["name"]) if key == "cylinders" else thread and thread.group(0)
                        if size:
                            values.append({"attribute_id": ids["size"], "nominal": {"type": "text", "value": size}})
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
    def bom(self, sku, revision, lines, release=True):
        body = {"sku": sku, "revision": revision,
                "lines": [{"sku": part, "pieces": pieces, **({"revision": rev} if rev else {})}
                          for part, pieces, rev in lines]}
        status, draft = self.manufacturing.call("POST", BOMS, body, expect=(201, 409))
        if release and status == 201:
            self.manufacturing.call("POST", f"{BOMS}/{sku}/{revision}/release",
                                    {"expected_version": draft["version"]})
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
        self.bom(a["drive_module"], "A", [(motor, 1, None), (drive, 1, None), (screw, 8, None)])
        self.bom(a["gearbox"], "A", [(gearbox, 1, None), (coupling, 1, None), (screw, 4, None)])
        self.bom(a["drive_unit"], "A", [(a["drive_module"], 1, "A"), (a["gearbox"], 1, "A")])
        self.bom(a["frame"], "A", [(profile, 6, None), (screw, 24, None)])
        self.bom(a["cabinet"], "A", [(plc, 1, None), (sensor, 2, None)])
        self.bom(a["guard"], "A", [(panel, 4, None), (sensor, 1, None), (screw, 16, None)])
        self.bom(machine, "A", [(a["frame"], 1, "A"), (a["drive_unit"], 2, "A"), (a["cabinet"], 1, "A"),
                                (a["guard"], 1, "A"), (valve, 2, None)])
        # Revision B: the valve replaced by its successor, two more profiles in the frame.
        self.bom(a["frame"], "B", [(profile, 8, None), (screw, 32, None)])
        # Revision B also wires the cabinet with a control cable and fixes the guard with M6 screws; it is
        # the reference the plausibility check compares the machine's next revision with.
        successor, cable, screws = roles["lifecycle"][1], roles["bom_cable"], "PRT-3905"
        self.bom(machine, "B", [(a["frame"], 1, "B"), (a["drive_unit"], 2, "A"), (a["cabinet"], 1, "A"),
                                (a["guard"], 1, "A"), (successor, 2, None), (cable, 1, None), (screws, 40, None)])
        self.manufacturing.call("PUT", f"{BOMS}/{machine}/B/reference", {})
        # Draft revision C deviates as a hurried copy would: the cable forgotten, the screws doubled and
        # another valve at a quite different price.
        self.bom(machine, "C", [(a["frame"], 1, "B"), (a["drive_unit"], 2, "A"), (a["cabinet"], 1, "A"),
                                (a["guard"], 1, "A"), (roles["bom_valve"], 2, None), (screws, 80, None)],
                 release=False)
        self.bom(a["frame"], "C", [(profile, 6, None), (screw, 24, None)], release=False)
        self.master.call("POST", f"/v1/articles/{self.article(a['frame'])['id']}/versions",
                         {"reason": self.text["draft"]}, expect=(201, 409))
        # The machine is assembled to order: the company switches assembly on.
        _, settings = self.manufacturing.call("GET", SETTINGS)
        if not settings["assembly"]:
            self.manufacturing.call("PUT", SETTINGS, {"expected_revision": settings["revision"], "assembly": True})

    def run(self, roles):
        self.units(roles)
        self.classes()
        self.lifecycle(roles)
        if self.manufacturing is not None:
            self.boms(roles)

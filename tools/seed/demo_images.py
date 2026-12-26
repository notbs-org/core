"""Pictures for the most visible demo articles, uploaded through Master Data's image API.

The pictures in images/ are drawn by draw_images.py (no photos, logos or trademarks). Machines get
the picture of their family, the demo assemblies and the common bought-in parts that of their kind,
books their cover and stationery its sketch. An article that already has a picture keeps it, so a
rerun uploads nothing. Without image storage the owner says so and the seed goes on without pictures.
"""
from pathlib import Path
from urllib.parse import urlencode

IMAGES = Path(__file__).with_name("images")
# At most this many articles of one part family get its picture: enough to see, quick to load.
PER_FAMILY = 4
# Family names (English, German) of tools/seed/master_data_words*.json → picture.
BOUGHT_IN = {
    "Servo motor": "servo", "Servoantrieb": "servo", "Servo drive": "power-supply", "Servoregler": "power-supply",
    "Planetary gearbox": "gearbox", "Planetengetriebe": "gearbox", "Worm gearbox": "gearbox",
    "Schneckengetriebe": "gearbox", "Three-phase motor": "motor", "Drehstrommotor": "motor",
    "Getriebemotor": "motor", "Linear guide rail": "rail", "Profilschiene": "rail", "Linear axis": "axis",
    "Linearantrieb": "axis", "PLC CPU": "plc", "SPS-Zentralbaugruppe": "plc", "PLC I/O module": "plc",
    "SPS-E/A-Baugruppe": "plc", "HMI touch panel": "hmi", "Bedienpanel": "hmi", "Inductive sensor": "sensor",
    "Induktiver Näherungsschalter": "sensor", "Photoelectric sensor": "sensor", "Lichttaster": "sensor",
    "Safety light curtain": "light-curtain", "Sicherheitslichtgitter": "light-curtain",
    "Pneumatic cylinder": "cylinder", "Pneumatikzylinder": "cylinder", "Compact cylinder": "cylinder",
    "Kompaktzylinder": "cylinder", "Solenoid valve": "valve", "Magnetventil": "valve", "Valve island": "pneumatics",
    "Ventilinsel": "pneumatics", "Socket head screw": "screw", "Zylinderschraube": "screw",
    "Power supply": "power-supply", "Netzteil": "power-supply", "Machine frame": "frame", "Maschinengestell": "frame",
}
SPARE = {"Toothed belt": "belt", "Zahnriemen": "belt", "Bearing set": "bearing", "Lagersatz": "bearing",
         "Conveyor belt": "conveyor", "Transportband": "conveyor"}
# The assemblies and the two machine families of demo_structure.py, by article number.
STRUCTURE = {"BG-4001": "part-frame", "BG-4002": "part-drive", "BG-4003": "part-cabinet", "BG-4004": "part-guard",
             "BG-4005": "part-drive", "BG-4006": "part-gearbox", "BG-4011": "part-axis", "BG-4012": "part-axis",
             "BG-4013": "part-gripper", "BG-4014": "part-light-curtain", "BG-4015": "part-pneumatics",
             "BG-4016": "part-column", "BG-4017": "part-gripper", "BG-4018": "part-conveyor",
             "MCH-1901": "machine-00", "MCH-1902": "machine-01"}
BOOKSTORE = {"SW-2001": "stationery-pen", "SW-2002": "stationery-fountain-pen", "SW-2003": "stationery-notebook",
             "SW-2004": "stationery-calendar", "GS-3001": "stationery-gift-card"}


def plan(data, profile, words=None):
    """Article number → picture name, the same on every run."""
    if profile == "bookstore":
        named = {a["sku"]: BOOKSTORE.get(a["sku"], f"book-{a['sku'].lower()}") for a in data["articles"]}
        return {sku: picture for sku, picture in named.items() if (IMAGES / f"{picture}.png").exists()}
    if profile == "it-services":
        return {}  # services have nothing to show
    chosen, seen = {}, {}
    families = [family["name"] for family in (words or {}).get("machines", [])]
    for article in data["articles"]:
        name, kind = article["name"], article["kind"]
        if kind == "machine":
            index = next((i for i, family in enumerate(families) if name.startswith(family + " ")), None)
            if index is not None:
                chosen[article["sku"]] = f"machine-{index:02d}"
            continue
        table = BOUGHT_IN if kind == "bought_in_part" else SPARE if kind == "spare_part" else {}
        family = next((family for family in sorted(table, key=len, reverse=True)
                       if name.startswith(family + " ")), None)
        if family and seen.get(family, 0) < PER_FAMILY:
            seen[family] = seen.get(family, 0) + 1
            chosen[article["sku"]] = f"part-{table[family]}"
    return {**chosen, **STRUCTURE}


def attach(master, data, profile, words=None):
    """Upload the planned pictures; returns how many were uploaded (0 without image storage)."""
    uploaded = 0
    for sku, picture in plan(data, profile, words).items():
        status, article = master.call("GET", f"/v1/articles:find-by-sku?{urlencode({'sku': sku})}",
                                      expect=(200, 404))
        if status == 404:
            continue  # an assembly of the history, which did not run
        _, gallery = master.call("GET", f"/v1/articles/{article['id']}/images")
        if not gallery["storage"]["configured"]:
            return 0
        if gallery["items"]:
            continue
        query = urlencode({"alt_text": article["name"][:250],
                           "expected_images_revision": gallery["images_revision"]})
        master.call("POST", f"/v1/articles/{article['id']}/images?{query}", (IMAGES / f"{picture}.png").read_bytes(),
                    expect=(201,), content_type="image/png")
        uploaded += 1
    return uploaded

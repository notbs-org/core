"""Import partners (CSV) and Articles (XLSX) through the running Master Data owner: dry run first,
nothing written before apply, bad rows reported by row number, a second import creates nothing."""
from io import BytesIO
import json
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen
from uuid import uuid4
from xml.sax.saxutils import escape
import zipfile

from identity_fixture import ORGANIZATION, OTHER_ORGANIZATION, TENANT, token
from smoke import base, request, wait_until_ready

CSV = "text/csv"
XLSX = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"


def upload(body, media_type, *, bearer=None, scope=(TENANT, ORGANIZATION), path="/v1/imports"):
    headers = {"Accept": "application/json", "Content-Type": media_type,
               "X-Nabs-Tenant": scope[0], "X-Nabs-Organization": scope[1]}
    if bearer is not False:
        headers["Authorization"] = f"Bearer {bearer or token()}"
    try:
        response = urlopen(Request(base + path, data=body, headers=headers, method="POST"), timeout=30)
    except HTTPError as error:
        response = error
    with response:
        raw = response.read()
        return response.status, json.loads(raw) if raw else None


def apply(import_id, **options):
    return request(f"/v1/imports/{import_id}/apply", b"{}", timeout=60, **options)


def statuses(report):
    return {row["row"]: row["status"] for row in report["rows"]}


def xlsx(rows):
    """A minimal workbook with one sheet; numbers stay numbers, text is an inline string."""
    def cell(value):
        if isinstance(value, (int, float)):
            return f"<c><v>{value}</v></c>"
        return f'<c t="inlineStr"><is><t>{escape(value)}</t></is></c>'
    sheet = "".join(f'<row r="{index}">{"".join(cell(v) for v in row)}</row>'
                    for index, row in enumerate(rows, start=1))
    main = "http://schemas.openxmlformats.org/spreadsheetml/2006/main"
    relations = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
    package = "http://schemas.openxmlformats.org/package/2006/relationships"
    parts = {
        "[Content_Types].xml": (
            '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
            '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
            '<Default Extension="xml" ContentType="application/xml"/>'
            '<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>'
            '<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>'
            '</Types>'),
        "_rels/.rels": (
            f'<Relationships xmlns="{package}"><Relationship Id="rId1" Target="xl/workbook.xml" '
            f'Type="{relations}/officeDocument"/></Relationships>'),
        "xl/workbook.xml": (
            f'<workbook xmlns="{main}" xmlns:r="{relations}"><sheets>'
            '<sheet name="Articles" sheetId="1" r:id="rId1"/></sheets></workbook>'),
        "xl/_rels/workbook.xml.rels": (
            f'<Relationships xmlns="{package}"><Relationship Id="rId1" Target="worksheets/sheet1.xml" '
            f'Type="{relations}/worksheet"/></Relationships>'),
        "xl/worksheets/sheet1.xml": f'<worksheet xmlns="{main}"><sheetData>{sheet}</sheetData></worksheet>',
    }
    buffer = BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, text in parts.items():
            archive.writestr(name, text)
    return buffer.getvalue()


def partner(code):
    status, _, page = request(f"/v1/partners?{urlencode({'query': code})}")
    assert status == 200, page
    return [item for item in page["items"] if item["code"] == code]


def main():
    wait_until_ready()
    run = uuid4().hex[:8].upper()
    customer, supplier = f"K-{run}", f"L-{run}"
    partners = (
        "code;name;roles;contact;street;postal_code;city;country;payment_days;currency;language;notes\n"
        f"{customer};Synthetische Werke GmbH;customer;Einkauf <einkauf@example.com>;Musterweg 1;70173;"
        "Stuttgart;DE;30;EUR;de;first customer\n"
        f"{supplier.lower()};Beispiel Antriebe KG;supplier;;;;;;;;;\n"
        f"K-BAD-{run};Synthetic Vendor;vendor;;;;Ulm;;;;;\n"
        f"{customer};Synthetic duplicate;customer;;;;;;;;;\n"
    ).encode()

    # Deny by default; only CSV and XLSX are read.
    assert upload(partners, CSV, bearer=False)[0] == 401
    assert upload(partners, CSV, bearer=token(subject="synthetic-reader"))[0] == 403
    assert upload(partners, "application/json")[0] == 415
    assert upload(b"name\nSynthetic\n", CSV)[0] == 422

    status, check = upload(partners, CSV)
    assert status == 201, check
    assert check["kind"] == "partners" and check["status"] == "checked" and check["result"] is None
    assert check["ignored_columns"] == ["notes"]
    assert statuses(check["check"]) == {2: "new", 3: "new", 4: "error", 5: "error"}, check
    assert check["check"]["counts"]["new"] == 2 and check["check"]["counts"]["error"] == 2
    bad = {row["row"]: row for row in check["check"]["rows"]}
    assert len(bad[4]["errors"]) == 2 and bad[5]["errors"] == [f"Repeats {customer} of row 2"], bad
    # The dry run writes nothing.
    assert partner(customer) == [] and partner(supplier) == []
    assert request(f"/v1/imports/{check['id']}")[2] == check
    errors = request(f"/v1/imports/{check['id']}?only=errors")[2]["check"]
    assert [row["row"] for row in errors["rows"]] == [4, 5] and errors["counts"] == check["check"]["counts"]
    assert request(f"/v1/imports/{check['id']}", scope=(TENANT, OTHER_ORGANIZATION))[0] == 403

    status, _, applied = apply(check["id"])
    assert status == 200, applied
    assert applied["status"] == "applied"
    assert statuses(applied["result"]) == {2: "created", 3: "created", 4: "error", 5: "error"}, applied
    [created] = partner(customer)
    assert created["roles"] == ["customer"] and created["profile"]["payment_days"] == 30
    assert created["addresses"]["delivery"]["city"] == "Stuttgart"
    assert partner(supplier)[0]["roles"] == ["supplier"]
    # A repeated apply answers the recorded result and writes nothing again.
    assert apply(check["id"])[2]["result"] == applied["result"]

    # The same file again: nothing new; a changed file names what changes.
    status, again = upload(partners, CSV)
    assert statuses(again["check"]) == {2: "unchanged", 3: "unchanged", 4: "error", 5: "error"}, again
    changed = partners.replace(b"Stuttgart;DE;30", b"Stuttgart;DE;45").replace(
        b"supplier;;;", b"supplier customer;;;")
    status, changes = upload(changed, CSV)
    rows = {row["row"]: row for row in changes["check"]["rows"]}
    assert rows[2]["status"] == "changed" and rows[2]["changes"] == ["payment_days"], rows
    assert rows[3]["changes"] == ["roles"], rows
    status, _, applied = apply(changes["id"])
    assert statuses(applied["result"])[2] == "updated", applied
    assert partner(customer)[0]["profile"]["payment_days"] == 45
    assert partner(supplier)[0]["roles"] == ["supplier", "customer"]
    assert len(partner(customer)) == 1

    # Articles from a workbook, with the supplier imported above; SKUs outside the seed ranges.
    machine, part = f"IMPM-{run}", f"IMPP-{run}"
    header = ["SKU", "Name", "Kind", "Currency", "Sales price", "Purchase price", "Price per",
              "Supplier code", "Lead time days"]
    articles = [
        header,
        [machine, "Synthetic press 40 t", "machine", "EUR", 48500, 39000, "", "", ""],
        [part, "Synthetic linear guide", "bought_in_part", "EUR", "18,90", 725, 100, supplier, 14],
        [f"IMPX-{run}", "Synthetic belt", "bought_in_part", "EUR", 4.5, 2, "", "L-UNKNOWN", 3],
    ]
    status, check = upload(xlsx(articles), XLSX)
    assert status == 201, check
    assert check["kind"] == "articles"
    assert statuses(check["check"]) == {2: "new", 3: "new", 4: "error"}, check
    assert request(f"/v1/articles:find-by-sku?sku={part}")[0] == 404
    status, _, applied = apply(check["id"])
    assert statuses(applied["result"]) == {2: "created", 3: "created", 4: "error"}, applied
    status, _, guide = request(f"/v1/articles:find-by-sku?sku={part}")
    assert status == 200, guide
    commercial = guide["commercial"]
    assert commercial["kind"] == "bought_in_part"
    assert commercial["sales_price"] == {"amount": "18.9", "currency": "EUR", "per": {"value": "100", "unit": "EA"}}
    assert commercial["preferred_supplier"] == {"partner_id": partner(supplier)[0]["id"], "lead_time_days": 14}
    articles[2][1] = "Synthetic linear guide 20 mm"
    status, check = upload(xlsx(articles[:3]), XLSX)
    assert statuses(check["check"]) == {2: "unchanged", 3: "changed"}, check
    assert check["check"]["rows"][1]["changes"] == ["name"]
    # The list Registry sends for several new Articles of the assistant or an AI program.
    listed = [f"IMPL{number}-{run}" for number in range(3)]
    table = "\n".join([
        "sku,name,kind,unit,currency,sales_price,purchase_price,supplier_code,lead_time_days,supplier_article_number",
        f'"{listed[0]}","Synthetic pipe 1/2"", blank","bought_in_part","EA","EUR","12","7.5","{supplier}","14","0012"',
        f'"{listed[1]}","Synthetic hour","service","H","EUR","95","","","",""',
        f'"{listed[2]}","Synthetic drawing","","","","","","","",""'])
    status, check = upload(table.encode(), CSV)
    assert set(statuses(check["check"]).values()) == {"new"}, check
    assert set(statuses(apply(check["id"])[2]["result"]).values()) == {"created"}
    pipe, hour, _ = [request(f"/v1/articles:find-by-sku?sku={sku}")[2] for sku in listed]
    assert pipe["name"] == 'Synthetic pipe 1/2", blank', pipe
    assert pipe["commercial"]["purchase_price"]["amount"] == "7.5", pipe
    assert pipe["commercial"]["preferred_supplier"]["supplier_article_number"] == "0012", pipe
    assert hour["commercial"]["sales_price"]["per"] == {"value": "1", "unit": "H"}, hour
    # What a list changes on an Article that is there: before and after, and only what it says.
    tagged = f"Synthetic{run}"
    offer = f'sku,purchase_price,lead_time_days,tags\n{listed[0]},"8,20",9,{tagged}\n{listed[2]},,,{tagged}'
    status, check = upload(offer.encode(), CSV)
    changed = check["check"]["rows"][0]
    per = {"value": "1", "unit": "EA"}
    assert changed["purchase"] == {
        "price": {"before": {"amount": "7.5", "currency": "EUR", "per": per},
                  "after": {"amount": "8.2", "currency": "EUR", "per": per}},
        "lead_time_days": {"before": 14, "after": 9}}, changed
    assert changed["tags"] == [{"name": tagged, "new": True}], changed
    assert statuses(apply(check["id"])[2]["result"]) == {2: "updated", 3: "updated"}
    pipe = request(f"/v1/articles:find-by-sku?sku={listed[0]}")[2]["commercial"]
    assert pipe["purchase_price"]["amount"] == "8.2" and pipe["sales_price"]["amount"] == "12", pipe
    bought = pipe["preferred_supplier"]
    assert (bought["lead_time_days"], bought["supplier_article_number"]) == (9, "0012"), pipe
    # Who may not see purchase prices does not see them in the check either.
    seen = request(f"/v1/imports/{check['id']}", bearer=token(subject="synthetic-article-clerk"))[2]
    assert set(seen["check"]["rows"][0]["purchase"]) == {"lead_time_days"}, seen
    # Another Article carries the tag now, so it is not new, also without a place in the list.
    status, check = upload(f"sku,supplier_code,tags\n{listed[0]},{supplier},\n{listed[1]},,{tagged}\n".encode(), CSV)
    assert statuses(check["check"]) == {2: "unchanged", 3: "changed"}, check
    assert check["check"]["rows"][1]["tags"] == [{"name": tagged, "new": False}], check
    # The same Article on two shelves is one Article; another value for it stays an error.
    shelf = f"IMPS-{run}"
    status, check = upload(f"SKU;Name;Sales price;Quantity;Shelf\n{shelf};Synthetic clamp;5;6;R1\n"
                           f"{shelf};Synthetic clamp;5;4;R2\n{shelf};Synthetic clamp;7;1;R3\n".encode(), CSV)
    assert statuses(check["check"]) == {2: "new", 3: "unchanged", 4: "error"}, check
    assert statuses(apply(check["id"])[2]["result"]) == {2: "created", 3: "unchanged", 4: "error"}
    # Who may not see purchase prices is told so per row, also for the price that is stored, and
    # imports the rest without the column; the stored price stays.
    clerk = {"bearer": token(subject="synthetic-article-clerk")}
    told = "purchase_price: you may not see or change purchase prices; leave this column out"
    status, check = upload(xlsx([header, articles[2]]), XLSX, **clerk)
    assert statuses(check["check"]) == {2: "error"} and check["check"]["rows"][0]["errors"] == [told], check
    assert statuses(apply(check["id"], **clerk)[2]["result"]) == {2: "error"}
    status, check = upload(xlsx([["SKU", "Name", "Kind"], [part, "Synthetic linear guide 20 mm", "bought_in_part"]]),
                           XLSX, **clerk)
    status, _, applied = apply(check["id"], **clerk)
    assert statuses(applied["result"]) == {2: "updated"}, applied
    kept = request(f"/v1/articles:find-by-sku?sku={part}")[2]
    assert kept["name"].endswith("20 mm") and kept["commercial"]["purchase_price"]["amount"] == "725", kept
    status, check = upload(xlsx([["SKU", "Name"], [part, "Synthetic linear guide"]]), XLSX)
    assert apply(check["id"])[0] == 200
    # An export with gaps changes nothing; only "-" clears a price or the supplier.
    gaps = [["SKU", "Name", "Purchase price", "Supplier code"], [part, "Synthetic linear guide", "", ""]]
    status, check = upload(xlsx(gaps), XLSX)
    assert statuses(check["check"]) == {2: "unchanged"}, check
    gaps[1][2:] = ["-", "-"]
    status, check = upload(xlsx(gaps), XLSX)
    assert check["check"]["rows"][0]["changes"] == ["purchase_price: cleared", "preferred_supplier: cleared"], check
    status, _, applied = apply(check["id"])
    assert statuses(applied["result"]) == {2: "updated"}, applied
    commercial = request(f"/v1/articles:find-by-sku?sku={part}")[2]["commercial"]
    assert commercial["kind"] == "bought_in_part" and commercial["sales_price"]["amount"] == "18.9", commercial
    assert commercial.get("purchase_price") is None and commercial.get("preferred_supplier") is None, commercial
    round_trip(run, customer, supplier, part)
    merged_partner(run)
    merged_supplier(run, supplier, part)
    print("Master Data import checks passed")


def merged_partner(run):
    """A row with the code of a merged duplicate names the partner kept and changes nothing."""
    kept, duplicate = f"KEPT-{run}", f"DUPL-{run}"
    rows = f"code;name;roles\n{kept};Synthetic Kept;customer\n{duplicate};Synthetic Kept GmbH;customer\n"
    assert apply(upload(rows.encode(), CSV)[1]["id"])[0] == 200
    pair = {"duplicate_id": partner(duplicate)[0]["id"], "kept_id": partner(kept)[0]["id"]}
    assert request("/v1/partners:merge", json.dumps(pair).encode())[0] == 200
    status, check = upload(rows.replace("Synthetic Kept", "Synthetic Renamed").encode(), CSV)
    _, _, applied = apply(check["id"])
    result = applied["result"]
    assert statuses(result) == {2: "updated", 3: "error"}, applied
    assert result["rows"][1]["errors"] == [f"Merged into {kept}; change that partner"], applied
    assert request(f"/v1/partners/{pair['duplicate_id']}")[2]["name"] == "Synthetic Kept GmbH"


def export(path, body=None, **options):
    """The file of a list and how many rows it says it has."""
    request_ = Request(base + path, data=body and json.dumps(body).encode(), headers={
        "Authorization": f"Bearer {options.get('bearer') or token()}", "Content-Type": "application/json",
        "X-Nabs-Tenant": TENANT, "X-Nabs-Organization": ORGANIZATION})
    with urlopen(request_, timeout=60) as response:
        return response.read(), int(response.headers["Nabs-Rows"])


def merged_supplier(run, supplier, part):
    """Articles follow a supplier merged into another one, and its old code still names it."""
    rows = [["SKU", "Name", "Supplier code", "Lead time days"], [part, "Synthetic linear guide", supplier, 14]]
    _, check = upload(xlsx(rows), XLSX)
    assert apply(check["id"])[0] == 200
    duplicate = partner(supplier)[0]
    body = {"code": f"KEEP-{run}", "name": "Beispiel Antriebe", "roles": ["supplier"]}
    kept = request("/v1/partners:register", json.dumps(body).encode())[2]
    pair = {"duplicate_id": duplicate["id"], "kept_id": kept["id"]}
    assert request("/v1/partners:merge", json.dumps(pair).encode())[0] == 200
    article = request(f"/v1/articles:find-by-sku?sku={part}")[2]
    assert article["commercial"]["preferred_supplier"] == {"partner_id": kept["id"], "lead_time_days": 14}, article
    _, check = upload(xlsx(rows), XLSX)
    assert statuses(check["check"]) == {2: "unchanged"}, check


def round_trip(run, customer, supplier, part):
    """An exported file imported again changes nothing; an edited one changes only the edit."""
    # A price quoted in another way than the other, a name that looks like a formula, a tag.
    odd = f"IMPR-{run}"
    status, check = upload(xlsx([
        ["SKU", "Name", "Kind", "Currency", "Sales price", "Price per", "Purchase price", "Purchase price per",
         "Supplier code", "Lead time days", "Supplier article number", "Minimum stock"],
        [odd, "-20 °C seal; \"flat\"", "bought_in_part", "EUR", "0.125", 1, "1234.5", 1000, supplier, 14, "0012", 5],
    ]), XLSX)
    status, _, applied = apply(check["id"])
    assert statuses(applied["result"]) == {2: "created"}, applied
    before = request(f"/v1/articles:find-by-sku?sku={odd}")[2]
    for format, media_type in (("csv", CSV), ("xlsx", XLSX)):
        for language in ("de", "en"):
            wanted = f"format={format}&language={language}"
            files = [export(f"/v1/articles:catalog/export?{wanted}", {"query": sku}) for sku in (part, odd)]
            files += [export(f"/v1/partners/export?{wanted}&query={code}") for code in (customer, supplier)]
            # The search also finds similar numbers; whatever it finds comes back unchanged.
            for sought, (file, rows) in zip((part, odd, customer, supplier), files):
                status, check = upload(file, media_type)
                assert status == 201 and set(statuses(check["check"]).values()) == {"unchanged"}, check
                assert rows == len(check["check"]["rows"]), (rows, check)
                assert sought in [row["key"] for row in check["check"]["rows"]], check
    file, _ = export("/v1/articles:catalog/export?format=csv&language=de", {"query": odd})
    text = file.decode("utf-8-sig")
    assert ";\"'-20 °C seal; \"\"flat\"\"\";" in text and ";1234,50;" in text, text
    status, check = upload(text.replace("1234,50", "1300", 1).encode("utf-8-sig"), CSV)
    changed = [row for row in check["check"]["rows"] if row["status"] != "unchanged"]
    assert [(row["key"], row["changes"]) for row in changed] == [(odd, ["purchase_price"])], check
    status, _, applied = apply(check["id"])
    after = request(f"/v1/articles:find-by-sku?sku={odd}")[2]
    before["commercial"]["purchase_price"]["amount"] = "1300"
    for article in (before, after):
        del article["revision"], article["commercial"]["updated_at"]
    assert after == before, (before, after)
    # Who may not see purchase prices gets a file without them, and imports it without a change.
    clerk = {"bearer": token(subject="synthetic-article-clerk")}
    file, _ = export("/v1/articles:catalog/export?format=csv", {"query": odd}, **clerk)
    assert odd in file.decode("utf-8-sig") and "Purchase price" not in file.decode("utf-8-sig"), file
    status, check = upload(file, CSV, **clerk)
    assert set(statuses(check["check"]).values()) == {"unchanged"}, check
    # Only the number of rows, without a file.
    file, rows = export("/v1/partners/export?count=true&role=supplier&query=" + supplier)
    assert file == b"" and rows >= 1, rows


if __name__ == "__main__":
    main()

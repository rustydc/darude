"""Project a Google API Python client checkout onto the reviewed wire surface.

Usage: python3 refresh.py /path/to/google-api-python-client/googleapiclient/discovery_cache/documents
The checked-in projections double as allowlists. New fields and operations
need explicit review. Missing upstream entries fail the refresh.
"""
import json
from pathlib import Path
import sys


def pick(node):
    if "$ref" in node:
        return {"$ref": node["$ref"]}
    result = {"type": node["type"]}
    if node["type"] == "array":
        item = node["items"]
        key = "$ref" if "$ref" in item else "type"
        result["items"] = {key: item[key]}
    return result


def update(before, source):
    if source["id"] != before["id"]:
        raise ValueError("Unexpected API")
    out = {k: source[k] for k in ("id", "revision", "rootUrl", "servicePath")}
    out["methods"] = {}
    out["schemas"] = {}
    for name, old in before["methods"].items():
        obj = source
        path = name.split(".")[1:]
        for segment in path[:-1]:
            obj = obj["resources"][segment]
        method = obj["methods"][path[-1]]
        entry = {k: method[k] for k in ("httpMethod", "path", "request", "response") if k in method}
        entry["parameters"] = {k: pick(method["parameters"][k]) for k in old["parameters"]}
        if "upload" in old:
            entry["upload"] = method["mediaUpload"]["protocols"]["simple"]["path"]
        out["methods"][name] = entry
    for name, old in before["schemas"].items():
        props = source["schemas"][name]["properties"]
        out["schemas"][name] = {"properties": {k: pick(props[k]) for k in old["properties"]}}
    return out


if __name__ == "__main__":
    for file in Path(__file__).parent.glob("*.json"):
        document = json.loads((Path(sys.argv[1]) / file.name).read_text())
        projected = update(json.loads(file.read_text()), document)
        file.write_text(json.dumps(projected, indent=2) + "\n")

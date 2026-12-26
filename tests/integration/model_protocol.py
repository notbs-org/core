"""How the assistant and its model talk, for scripted models in tests."""
import json
import re


def tool_call(name, arguments):
    return f"<tool_call>{json.dumps({'name': name, 'arguments': arguments})}</tool_call>"


def tool_results(messages):
    """What the tools returned since the person's last question, in order."""
    found = []
    for message in messages:
        found += re.findall(r"<tool_response name=\"[^\"]*\">\n(.*)\n</tool_response>", message["content"])
    return [json.loads(result) for result in found]

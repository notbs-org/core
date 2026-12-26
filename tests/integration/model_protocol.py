"""How the assistant and its model talk, for scripted models in tests."""
import json


def said(text):
    """A reply in words."""
    return {"role": "assistant", "content": text}


def tool_call(name, arguments):
    """A reply that calls one tool."""
    return {"role": "assistant", "content": None, "tool_calls": [
        {"id": "call00001", "type": "function", "function": {"name": name, "arguments": json.dumps(arguments)}}]}


def tool_results(messages):
    """What the tools returned since the person's last question, in order."""
    return [json.loads(message["content"]) for message in messages if message["role"] == "tool"]


def tool_names(request):
    """The tools the model may call."""
    return {tool["function"]["name"] for tool in request["tools"]}


def tools_size(request):
    """What the tools add to the input at most, in tokens: their bytes and a few for each."""
    offers = (tool["function"] for tool in request["tools"])
    return sum(8 + len((offer["name"] + offer["description"] + json.dumps(
        offer["parameters"], ensure_ascii=False, separators=(",", ":"))).encode()) for offer in offers)

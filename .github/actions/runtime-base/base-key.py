"""Hash the runtime-base recipe and its inputs independently of engine stages."""

import hashlib
import json
import os
import re
from pathlib import Path

dockerfile = Path(os.environ["FILE"]).read_text()
stages = re.split(r"(?im)(?=^FROM )", dockerfile)
base = next(
    stage for stage in stages[1:] if stage.splitlines()[0].endswith(" AS runtime-base")
)
parent_args = re.findall(r"\$\{(\w+)\}", base.splitlines()[0])
global_defaults = dict(re.findall(r"(?m)^ARG (\w+)=(.*)$", stages[0]))
base_args = set(parent_args + re.findall(r"(?m)^ARG (\w+)", base))
overrides = dict(line.split("=", 1) for line in os.environ["ARGS"].splitlines() if line)
inputs = [
    base.strip(),
    {name: global_defaults.get(name) for name in parent_args},
    {name: overrides[name] for name in base_args if name in overrides},
    os.environ["PLATFORMS"],
]
print(hashlib.sha256(json.dumps(inputs, sort_keys=True).encode()).hexdigest())

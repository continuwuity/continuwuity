import json
import os, os.path, re

test_logs = {}
test_results = {}

with open("test_logs.jsonl") as log_file:
    while True:
        if len(line := log_file.readline()) > 0:
            line = json.loads(line)
            if "Test" in line:
                if line["Action"] == "output":
                    logs = test_logs.get(line["Test"], [])
                    logs.append(re.sub("\\[[a-z0-9]+?m", "", line["Output"].rstrip()))
                    test_logs[line["Test"]] = logs
                elif line["Action"] == "pass":
                    test_results[line["Test"]] = "pass"
                elif line["Action"] == "fail":
                    test_results[line["Test"]] = "fail"
                elif line["Action"] == "skip":
                    test_results[line["Test"]] = "skip"
        else:
            break

os.makedirs("test_logs/pass/", exist_ok=True)
os.makedirs("test_logs/fail/", exist_ok=True)

for test, logs in test_logs.items():
    if test_results[test] == "skip":
        continue
    root = f"test_logs/{test_results[test]}/"
    dir_path, file_name = os.path.split(test)
    if dir_path:
        os.makedirs(os.path.join(root, dir_path), exist_ok=True)

    with open(os.path.join(root, dir_path, f"{file_name}.txt"), "w") as file:
        file.write("\n".join(logs))

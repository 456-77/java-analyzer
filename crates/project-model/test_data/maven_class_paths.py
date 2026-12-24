#!/usr/bin/env python3
"""Fills in the class paths of maven_class_paths.txt with the answers of real Maven installations.

usage: maven_class_paths.py <maven 3 home> <maven 4 home>

The analyzer's test reads only the table, so CI needs neither Maven nor the network. Run this after
changing a case, on Linux or macOS with JAVA_HOME set; Maven downloads its plugins into a
temporary repository.
"""

import os
import re
import subprocess
import sys
import tempfile
import zipfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

TABLE = Path(__file__).with_suffix(".txt")
PLUGIN = "org.apache.maven.plugins:maven-dependency-plugin:3.8.1:build-classpath"


def pom(artifact, version, body):
    return (
        "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>"
        f"<artifactId>{artifact}</artifactId><version>{version}</version>\n{body}</project>\n"
    )


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def read_table(lines):
    """Yields (header, {section: body}) for every library and case."""
    header, sections, section = None, {}, "body"
    for line in lines + ["library end-0"]:
        if line.startswith(("library ", "case ")):
            if header:
                yield header, sections
            header, sections, section = line, {}, "body"
        elif line in ("parent", "app"):
            section = line
            sections[section] = ""
        elif line.startswith(("<", " ")):
            sections[section] = sections.get(section, "") + line + "\n"


def class_path(maven, repo, project):
    """The test class path in order; entries outside the compile scope are marked."""
    paths = {}
    for scope in ("test", "compile", "runtime"):
        out = project / f"{scope}.txt"
        run = subprocess.run(
            [f"{maven}/bin/mvn", "-B", "-q", f"-Dmaven.repo.local={repo}", PLUGIN,
             f"-DincludeScope={scope}", f"-Dmdep.outputFile={out}"],
            cwd=project / "app", capture_output=True, text=True,
        )
        if run.returncode:
            sys.exit(f"{project}: {run.stdout}")
        paths[scope] = [Path(p).stem for p in out.read_text().split(":") if p.endswith(".jar")]
    marks = {(True, True): "", (True, False): ":provided", (False, True): ":runtime", (False, False): ":test"}
    return " ".join(
        name + marks[name in paths["compile"], name in paths["runtime"]] for name in paths["test"]
    )


def main():
    maven3, maven4 = sys.argv[1:]
    lines = TABLE.read_text().splitlines()
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        cases = []
        for header, sections in read_table(lines):
            kind, name = header.split(" ", 1)
            if kind == "case":
                cases.append(name)
            for install in ("maven3", "maven4"):
                repo = tmp / install / "repo"
                if kind == "library":
                    artifact, version = name.rsplit("-", 1)
                    base = repo / "g" / artifact / version / name
                    write(Path(f"{base}.pom"), pom(artifact, version, sections.get("body", "")))
                    with zipfile.ZipFile(f"{base}.jar", "w") as jar:
                        jar.writestr("META-INF/MANIFEST.MF", "Manifest-Version: 1.0\n")
                    continue
                project = tmp / install / name
                parent = (
                    "<parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version></parent>\n"
                    if "parent" in sections else ""
                )
                if parent:
                    write(project / "pom.xml", pom("parent", "1", "<packaging>pom</packaging>\n" + sections["parent"]))
                write(project / "app/pom.xml", pom("app", "1", parent + sections["app"]))
        answers = {}
        for install, maven in (("maven3", maven3), ("maven4", maven4)):
            ask = lambda name: class_path(maven, tmp / install / "repo", tmp / install / name)
            ask(cases[0])  # downloads the plugins once
            with ThreadPoolExecutor(4) as pool:
                answers[install] = dict(zip(cases, pool.map(ask, cases)))
    result, name = [], None
    for line in lines + [""]:
        if re.match(r"(maven3|maven4): ", line):
            continue
        if line.startswith("case "):
            name = line[5:]
        if not line and name:
            both = answers["maven3"][name], answers["maven4"][name]
            result.append(f"maven3: {both[0]}")
            if both[0] != both[1]:
                result.append(f"maven4: {both[1]}")
            name = None
        result.append(line)
    TABLE.write_text("\n".join(result).rstrip() + "\n")


if __name__ == "__main__":
    main()

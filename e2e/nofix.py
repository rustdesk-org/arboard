"""Removes the call to dibv5_holds_declared_data from a tree with bounds.patch applied (the test stays)."""
import re
import sys

p = sys.argv[1]
s = open(p, encoding="utf-8").read()
new, n = re.subn(r"\n\t\tif !dibv5_holds_declared_data\(.*?\n\t\t\}\n", "\n", s, flags=re.S)
assert n == 1, n
open(p, "w", encoding="utf-8").write(new.replace("\tfn dibv5_holds_declared_data(", "\t#[allow(dead_code)]\n\tfn dibv5_holds_declared_data(", 1))

"""Group the differences in dist/golden-all.txt."""
import re, collections, sys
t = open('dist/golden-all.txt').read(); C = collections.Counter(); ex = {}
for m in re.finditer(r"^  (\S+) \[(.*?)\]\n    (.*)\n    expected (.*)\n    actual   (.*)$", t, re.M):
    c, s, p, e, a = m.groups(); k = ('/'.join(c.split('/')[:2]), re.sub(r'\d+', 'N', p), e[:70], a[:90]); C[k] += 1; ex.setdefault(k, c)
for k, n in C.most_common(int(sys.argv[1])): print(n, *k, ex[k], sep=' | ')

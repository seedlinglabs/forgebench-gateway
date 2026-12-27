"""Run ../blood/conform with its mock provider behind TLS. Arguments are those of conform.py."""
import os, ssl, sys

sys.path.insert(0, "/p/blood/conform")
sys.dont_write_bytecode = True
import conform, lab

if os.environ.get("CONFORM_CA"):
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(os.environ["CONFORM_CERT"], os.environ["CONFORM_KEY"])
    plain = lab.Mock._serve

    def serve(self, c, n):
        try:
            c.settimeout(10)
            c = ctx.wrap_socket(c, server_side=True)
            assert c.version() == "TLSv1.3"
        except OSError:
            return c.close()
        plain(self, c, n)

    lab.Mock._serve = serve
conform.main()

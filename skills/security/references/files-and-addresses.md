# Files from users, and addresses the server opens for them

## Uploads

1. **Size** is limited while reading, before the file is whole in memory, and in the proxy too. See it: send one byte
   more than allowed (413), and a request without `Content-Length`.
2. **Type** comes from the content: decode the picture, parse the document. The name's ending and the `Content-Type` are
   words of the sender. Accept a short list of types. See it: a web page renamed to `.png` is refused.
3. **Name**: store under an id you make. The original name is only text for the page: escape it, cut its length.
4. **Place**: outside the folder the web server serves and runs code from. A download goes through a route that checks
   whose file it is, or through a signed address that ends after minutes.
5. **Sending back**: `X-Content-Type-Options: nosniff`, the type you found, and `Content-Disposition: attachment` for
   everything that is not a picture, sound or film you have decoded. SVG and HTML can hold scripts: give them out as a
   download, from another host name, or with `Content-Security-Policy: sandbox`.
6. **Limit** for each account: number and total size. Delete parts of uploads that broke off.

**Pictures.** A small file can unpack to billions of pixels. Pillow warns above 89,478,485 pixels and raises only above
twice that; sharp refuses above 268,402,689 (`limitInputPixels`). Set a lower one that fits the product. Name the formats:
`Image.open(f, formats=["JPEG", "PNG", "WEBP"])`. Photos carry the place where they were taken: write the picture anew.
Turn it by its EXIF orientation first. Then Pillow and sharp drop EXIF unless you keep it, but Pillow carries the text
comment of a JPEG over: save with `comment=b""` (tried with 13.0).

**Archives.** Do not call `extractall`: Python's own manual says that the filter `data` is not enough, several ways around
it were found in 2026, and it limits no sizes. Write the plain files yourself: path inside the target, no links, no
devices, and count files and unpacked bytes while writing, because the sizes in the header can lie. The skill `isolation`
has tried code for it in `references/files.md`. See it: an archive with `../../x`, one with a link to `/etc`, one with
50 MB of zeros (about 50 KB packed).

**Straight to object storage.** A signed PUT address does not check the type of the content. For S3, a POST policy with
`["content-length-range", 1, 10485760]` limits the size. Look at the object after the upload and before anybody else can
open it.

**Documents and XML.** External entities in XML off. A program that turns HTML into PDF or pictures is a browser inside
your network: it opens `file:///` and inner addresses found in the HTML, so the next part holds for it too.

## Addresses the server opens (webhooks, link previews, import from URL, avatars)

If the service only ever talks to known hosts, compare with a list of exact host names, follow no redirects, and stop
there. If any host is allowed, all of this is needed:

- Only `http` and `https`, no user name in the address.
- Look the name up, refuse if one of the answers is not a public address, and connect to the address you checked. A check
  followed by a normal fetch looks the name up twice, and the second answer can be another one.
- Follow redirects yourself, few, with the full check for each.
- Limits for time and size. A timeout for each read does not stop a server that sends a byte a second: limit the whole.
- Send no cookies, keys or inner headers along. Tell the user "not reachable", not the inner error or the body.
- What must be closed: own machine, private nets, `169.254.169.254` and `fd00:ec2::254` (keys of the cloud machine),
  `100.64.0.0/10`, multicast, IPv4 inside IPv6 (`::ffff:127.0.0.1`, `64:ff9b::7f00:1`), Azure's `168.63.129.16`, which looks
  public.
- An outgoing proxy set in the environment looks names up itself. Then the rule has to stand in that proxy.

One request with Python's standard library (tried on 3.14; 3.13 corrected some ranges in `is_global`). `closing` is from
`contextlib`. For a redirect the caller makes the next address with `urljoin(url, location)` and calls it again, at most
three times. A server can drip its headers too, so the job around it needs a time limit as well:

```python
def is_public(text):
    ip = ipaddress.ip_address(text)
    ip = getattr(ip, "ipv4_mapped", None) or ip
    return (ip.is_global and not ip.is_multicast and not ip.is_reserved
            and not getattr(ip, "is_site_local", False) and str(ip) != "168.63.129.16")

def open_checked(target, timeout, source, allowed=is_public):
    host, port = target
    found = [a[4][0] for a in socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)]
    if not all(allowed(a) for a in found):
        raise ValueError("this address is not allowed")
    return socket.create_connection((found[0], port), timeout)

def get_once(url, limit=5_000_000, seconds=20, opener=open_checked):
    u = urlsplit(url)
    if u.scheme not in ("http", "https") or not u.hostname or u.username:
        raise ValueError("this address is not allowed")
    kind = http.client.HTTPSConnection if u.scheme == "https" else http.client.HTTPConnection
    end, body = time.monotonic() + seconds, b""
    with closing(kind(u.hostname, u.port or kind.default_port, timeout=10)) as conn:
        conn._create_connection = opener      # the certificate is still checked for the name
        conn.request("GET", (u.path or "/") + ("?" + u.query if u.query else ""))
        answer = conn.getresponse()
        while part := answer.read1(65536):
            body += part
            if len(body) > limit or time.monotonic() > end:
                raise ValueError("the answer is too large or too slow")
    return answer.status, answer.getheader("Location"), body
```

`is_global` alone is not enough: it is true for multicast and for `64:ff9b::/96`.

**Node**: `http.request` takes a `lookup` function that can check and refuse. It is not called when the address is already
a number, so check `net.isIP(host)` first, without the brackets of IPv6. Since Node 20 it is asked with `all: true` and must
then return a list. **Go**: `net.Dialer.Control` gets the number that is about to be dialled, also after a redirect: refuse
there, and set no `Proxy` in the transport.

**Tests** need a local server, which the rule forbids. Hand the rule in as an argument (`allowed=` above) from the test. No
variable in the product that switches it off. Then try with the real rule: `http://127.0.0.1`, `http://[::1]`,
`http://2130706433` (127.0.0.1 as one number), `http://169.254.169.254`, `http://[::ffff:10.0.0.1]`,
`file:///etc/passwd`, a name that resolves to 127.0.0.1, and an allowed host that redirects to one of them. Watch that the local server got no call.

Sources: cheatsheetseries.owasp.org (File Upload, Server Side Request Forgery Prevention), docs.python.org/3/library
(ipaddress, tarfile), nodejs.org/api/net.html, pillow.readthedocs.io, sharp.pixelplumbing.com, learn.microsoft.com
(IP address 168.63.129.16)

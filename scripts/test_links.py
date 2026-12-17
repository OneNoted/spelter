"""Exercise the application through its gateway on an isolated kind cluster."""
import base64
import http.client
import json
import os
import secrets
import subprocess
import time
from urllib.parse import urlparse


def kube(*args):
    return subprocess.check_output(
        ["kubectl", "--context", context, "-n", namespace, *args], text=True, timeout=100
    ).strip()


context = os.environ["SPELTER_KUBE_CONTEXT"]
namespace = os.environ["SPELTER_KUBE_NAMESPACE"]
url = urlparse(os.environ["SPELTER_URL"])
assert os.environ["KUBECONFIG"] and context.startswith("kind-spelter-")
assert namespace.startswith("links-") and url.hostname == "127.0.0.1"
token = base64.b64decode(kube("get", "secret", "editor", "-o", "jsonpath={.data.token}")).decode()
assert len(token) == 64


def request(method, path, status, data=None, bearer=None):
    connection = http.client.HTTPConnection(url.hostname, url.port, timeout=10)
    headers = {"Content-Type": "application/json"}
    if bearer is not None:
        headers["Authorization"] = "Bearer " + bearer
    connection.request(method, path, None if data is None else json.dumps(data), headers)
    response = connection.getresponse()
    content = response.read().decode()
    connection.close()
    assert response.status == status, (method, path, response.status, status)
    assert token not in content
    return response, content


def clicks():
    return json.loads(request("GET", "/links/" + slug, 200, bearer=token)[1])["clicks"]


def wait_count(expected):
    for _ in range(100):
        if clicks() == expected:
            return
        time.sleep(0.1)
    raise AssertionError(f"expected {expected} clicks, got {clicks()}")


def sql(query):
    return kube("exec", "deploy/postgres", "--", "psql", "-U", "migrator", "-d", "links", "-Atc", query)


def stream(user, *args):
    auth = {"publish": "PUBLISH_PASSWORD", "consume": "CONSUME_PASSWORD"}[user]
    return kube("exec", "deploy/events", "--", "sh", "-c",
                f'REDISCLI_AUTH="${auth}" exec redis-cli --raw --user "$@"', "stream", user, *args)


slug = "docs-" + secrets.token_hex(4)
target = "https://example.org/documents?view=full"
link = {"slug": slug, "target": target}
request("GET", "/ready", 200)
request("GET", "/" + slug, 404)
request("POST", "/links", 401, link)
request("POST", "/links", 401, link, "incorrect")
request("POST", "/links", 400, {**link, "target": "file:///etc/hosts"}, token)
request("POST", "/links", 201, link, token)
request("POST", "/links", 409, link, token)
request("GET", "/links/" + slug, 401)
assert clicks() == 0
for _ in range(2):
    assert request("GET", "/" + slug, 307)[0].getheader("location") == target
wait_count(2)
logs = kube("logs", "deploy/redirect")
assert "cache miss" in logs and "cache hit" in logs
print("Links authentication, creation, cache miss, cache hit, redirect and analytics passed", flush=True)

if os.environ.get("SPELTER_TEST_RECOVERY") == "1":
    assert "NOPERM" in stream("publish", "XREADGROUP", "GROUP", "analytics", "counter",
                               "STREAMS", "clicks", ">")
    assert "NOPERM" in stream("consume", "XADD", "clicks", "*", "slug", slug)
    print("Queue publisher and consumer can only perform their respective operations", flush=True)
    # Reproduce a crash after the INSERT, before XACK. Restart the actual worker.
    kube("scale", "deployment/analytics", "--replicas=0")
    try:
        kube("wait", "--for=delete", "pod", "-l", "app.kubernetes.io/name=analytics", "--timeout=80s")
        event = stream("publish", "XADD", "clicks", "*", "slug", slug)
        assert all(part.isdigit() for part in event.split("-"))
        taken = stream("consume", "XREADGROUP", "GROUP", "analytics", "counter", "COUNT", "1",
                       "STREAMS", "clicks", ">")
        assert event in taken, "pending delivery not found"
        sql(f"INSERT INTO clicks(event, slug) VALUES ('{event}', '{slug}')")
        wait_count(3)
    finally:
        kube("scale", "deployment/analytics", "--replicas=1")
    kube("rollout", "status", "deployment/analytics", "--timeout=60s")
    for _ in range(50):
        if f"click acknowledged {event} inserted=0" in kube("logs", "deploy/analytics"):
            break
        time.sleep(0.2)
    assert f"click acknowledged {event} inserted=0" in kube("logs", "deploy/analytics")
    assert clicks() == 3
    assert request("GET", "/" + slug, 307)[0].getheader("location") == target
    wait_count(4)
    print("Analytics acknowledged a pending event without double counting, then processed a new click", flush=True)
    # Check permissions at the database, independent of the grant declarations.
    assert sql("""SELECT has_table_privilege('links_reader','links','SELECT')
        AND NOT has_table_privilege('links_reader','links','INSERT')
        AND NOT has_table_privilege('links_writer','clicks','INSERT')
        AND has_table_privilege('links_analytics','clicks','INSERT')
        AND NOT has_table_privilege('links_analytics','clicks','DELETE')
        AND NOT has_table_privilege('links_cleanup','links','DELETE')""") == "t"
    sql(f"UPDATE clicks SET occurred = now() - interval '31 days' WHERE event = '{event}'")
    job = "expire-" + secrets.token_hex(4)
    kube("create", "job", job, "--from=cronjob/cleanup")
    kube("wait", "--for=condition=complete", "job/" + job, "--timeout=60s")
    assert clicks() == 3
    kube("delete", "job", job)
    print("Database permissions and scheduled cleanup passed", flush=True)

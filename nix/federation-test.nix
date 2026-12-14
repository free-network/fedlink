# Federation with a real Mastodon: a bridge VM (Freenet node in local mode,
# fedlink-bridge, nginx) and a Mastodon VM, both serving HTTPS from a test CA.
#
#   nix build .#checks.x86_64-linux.federation -L
#   nix run .#checks.x86_64-linux.federation.driverInteractive   # to poke at it
{ pkgs, freenet, fedlinkModule, fedlink-cli }:
let
  # A CA plus one certificate for both hosts. rustls needs subjectAltName and
  # refuses a CA certificate used as the server's own.
  certs = pkgs.runCommand "fedlink-test-certs" { nativeBuildInputs = [ pkgs.openssl ]; } ''
    mkdir -p $out && cd $out
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
      -keyout ca.key -out ca.pem -subj /CN=fedlink-test-ca -days 36500
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
      -keyout key.pem -out req.csr -subj /CN=fedlink-test
    printf 'subjectAltName=DNS:mastodon.test,DNS:bridge.test\nextendedKeyUsage=serverAuth\n' > ext
    openssl x509 -req -in req.csr -CA ca.pem -CAkey ca.key -CAcreateserial \
      -out cert.pem -days 36500 -extfile ext
  '';

  # Both Mastodon and activitypub_federation refuse to federate with private
  # and documentation addresses, so the test network uses a public-looking
  # range. ponytail: 11.0.0.0/8 is real address space; harmless on the VMs'
  # isolated VLAN.
  hosts = ''
    11.0.0.1 mastodon.test
    11.0.0.2 bridge.test
  '';
  common = address: {
    networking.interfaces.eth1.ipv4.addresses = [{ inherit address; prefixLength = 24; }];
    networking.extraHosts = hosts;
    networking.firewall.allowedTCPPorts = [ 80 443 ];
    security.pki.certificateFiles = [ "${certs}/ca.pem" ];
    environment.systemPackages = [ pkgs.jq ];
  };
  tls = {
    enableACME = pkgs.lib.mkForce false;
    sslCertificate = "${certs}/cert.pem";
    sslCertificateKey = "${certs}/key.pem";
  };

  # Any app path will do: the test registers through it as Radica would.
  clientApp = "/v1/contract/web/9y6dAXDaEwWqQN2K7DrLk2HKLNumkymZXgMGqKoUCBYm/";

  # An API token for alice, made the way the app would get one through OAuth.
  tokenScript = pkgs.writeText "token.rb" ''
    user = Account.find_local!("alice").user
    app = Doorkeeper::Application.create!(name: "fedlink-test",
      redirect_uri: "urn:ietf:wg:oauth:2.0:oob", scopes: "read write follow")
    token = Doorkeeper::AccessToken.create!(application: app,
      resource_owner_id: user.id, scopes: "read write follow")
    puts "TOKEN=#{token.plaintext_token}"
  '';
in
pkgs.testers.runNixOSTest {
  name = "fedlink-federation";

  nodes.mastodon = {
    imports = [ (common "11.0.0.1") ];
    virtualisation.memorySize = 3072;
    services.mastodon = {
      enable = true;
      configureNginx = true;
      localDomain = "mastodon.test";
      enableUnixSocket = false;
      streamingProcesses = 1;
      smtp = {
        createLocally = false;
        fromAddress = "mastodon@mastodon.test";
      };
      # Skips the MX lookup that rejects alice@example.com offline.
      extraConfig.EMAIL_DOMAIN_ALLOWLIST = "example.com";
      # Secure mode, as mastodon.social and infosec.exchange run: the bridge's
      # fetches must be signed, Host included.
      extraConfig.AUTHORIZED_FETCH = "true";
    };
    services.nginx.virtualHosts."mastodon.test" = tls;
  };

  nodes.bridge = {
    imports = [ (common "11.0.0.2") fedlinkModule ];
    virtualisation.memorySize = 2048;
    environment.systemPackages = [ fedlink-cli pkgs.sqlite pkgs.openssl ];

    # ponytail: no NixOS module upstream; local mode keeps the node off the network.
    systemd.services.freenet = {
      wantedBy = [ "multi-user.target" ];
      environment.HOME = "/var/lib/freenet";
      serviceConfig = {
        ExecStart = "${pkgs.lib.getExe freenet} local --ws-api-port 7509"
          + " --config-dir /var/lib/freenet/config --data-dir /var/lib/freenet/data";
        DynamicUser = true;
        # freenet exits if these do not exist yet.
        StateDirectory = [ "freenet" "freenet/config" "freenet/data" ];
      };
    };

    services.fedlink-bridge = {
      enable = true;
      settings = {
        domain = "bridge.test";
        node = "ws://127.0.0.1:7509/v1/contract/command?encodingProtocol=native";
        # The portal loop (registrations, requests) runs with any page.
        portal = "${pkgs.writeTextDir "index.html" "<p>portal</p>"}";
        # A client app's meta contract, as Radica's.
        client_apps = [ clientApp ];
        poll_secs = 15;
      };
    };
    systemd.services.fedlink-bridge.after = [ "freenet.service" ];

    services.nginx = {
      enable = true;
      recommendedProxySettings = true;
      virtualHosts."bridge.test" = tls // {
        forceSSL = true;
        locations."/".proxyPass = "http://127.0.0.1:8080";
      };
    };
  };

  testScript = ''
    import json
    import shlex
    import time

    def wait_for(what, check, timeout=300):
        """Retry `check` until it returns something truthy, and return that."""
        with subtest(what):
            deadline = time.monotonic() + timeout
            while True:
                value = check()
                if value:
                    return value
                if time.monotonic() > deadline:
                    raise Exception(f"timed out waiting for: {what}")
                time.sleep(2)

    def api(method, path, body=None):
        cmd = f"curl -sSg --fail-with-body -X {method} -H 'Authorization: Bearer {token}'"
        if body is not None:
            cmd += " -H 'Content-Type: application/json' --data " + shlex.quote(json.dumps(body))
        return json.loads(mastodon.succeed(f"{cmd} 'https://mastodon.test/api{path}'"))

    def admin(method, path, body=None):
        cmd = f"curl -sS --fail-with-body -X {method}"
        if body is not None:
            cmd += " -H 'Content-Type: application/json' --data " + shlex.quote(json.dumps(body))
        out = bridge.succeed(f"{cmd} http://127.0.0.1:8081/api{path}")
        return json.loads(out) if out.strip() else None

    def inbox(account="blog"):
        out = bridge.succeed(f"fedlink inbox --bridge {bridge_key} --account {account}")
        return [json.loads(line) for line in out.splitlines() if line.strip()]

    def source():
        return admin("GET", "/status")["sources"][0]

    start_all()
    mastodon.wait_for_unit("mastodon-web.service")
    mastodon.wait_for_open_port(55001)
    mastodon.wait_for_unit("mastodon-sidekiq-all.service")
    mastodon.wait_for_unit("nginx.service")
    mastodon.wait_for_open_port(443)
    bridge.wait_for_unit("freenet.service")
    bridge.wait_for_open_port(7509)
    bridge.wait_for_unit("fedlink-bridge.service")
    bridge.wait_for_open_port(8081)
    bridge.wait_for_unit("nginx.service")
    bridge.wait_for_open_port(443)

    with subtest("both hosts reach each other over TLS"):
        bridge.succeed("curl -sSf https://mastodon.test/api/v1/instance")
        mastodon.succeed("curl -sS -o /dev/null https://bridge.test/")

    with subtest("set up alice on Mastodon"):
        mastodon.succeed("mastodon-tootctl accounts create alice --email=alice@example.com --confirmed")
        mastodon.succeed("mastodon-tootctl accounts approve alice")
        # mastodon-tootctl's environment, running `rails runner` instead.
        mastodon.succeed(
            "sed 's|/bin/tootctl |/bin/rails runner |' $(readlink -f $(command -v mastodon-tootctl))"
            " > /root/mastodon-rails && chmod +x /root/mastodon-rails"
        )
        out = mastodon.succeed("/root/mastodon-rails ${tokenScript}")
        token = [l for l in out.splitlines() if l.startswith("TOKEN=")][0][len("TOKEN="):]
        alice = api("GET", "/v1/accounts/verify_credentials")["id"]

    with subtest("set up the blog source on the bridge"):
        owner = bridge.succeed("fedlink keygen /root/owner.key").strip()
        admin("POST", "/sources", {
            "name": "blog",
            "display_name": "Freenet blog",
            "summary": "<p>Bridged from Freenet</p>",
            "site": None,
            "feed_path": None,
            "owner_key": owner,
            "enabled": True,
        })
        bridge_key = admin("GET", "/status")["bridge_key"]

    first = bridge.succeed("fedlink post --key /root/owner.key '<p>First post from Freenet</p>'").strip()
    wait_for("the bridge publishes the first outbox post", lambda: source()["posts"] == 1)

    blog = wait_for(
        "alice finds @blog@bridge.test",
        lambda: [a for a in api("GET", "/v2/search?type=accounts&resolve=true&q=blog@bridge.test")["accounts"]
                 if a["acct"] == "blog@bridge.test"],
    )[0]
    assert blog["display_name"] == "Freenet blog", blog

    api("POST", f"/v1/accounts/{blog['id']}/follow")
    wait_for(
        "the bridge accepts alice's follow",
        lambda: api("GET", f"/v1/accounts/relationships?id[]={blog['id']}")[0]["following"],
    )
    wait_for("the bridge records the follower", lambda: source()["followers"] == 1)

    second = bridge.succeed("fedlink post --key /root/owner.key '<p>Second post, for followers</p>'").strip()
    status = wait_for(
        "the new post reaches alice's home timeline",
        lambda: next((s for s in api("GET", "/v1/timelines/home")
                      if s["account"]["acct"] == "blog@bridge.test" and "Second post" in s["content"]), None),
    )

    api("POST", "/v1/statuses", {
        "status": "@blog@bridge.test Nice post from Mastodon!",
        "in_reply_to_id": status["id"],
        "visibility": "public",
    })
    api("POST", f"/v1/statuses/{status['id']}/favourite")
    reply = wait_for(
        "alice's reply lands in the Freenet inbox",
        lambda: next((e for e in inbox() if e["type"] == "note" and "Nice post" in e["content"]), None),
    )
    assert reply["reply_to"] == second, reply
    assert reply["actor"]["handle"] == "@alice@mastodon.test", reply
    wait_for(
        "alice's like lands in the Freenet inbox",
        lambda: any(e["type"] == "like" and e["post"] == second for e in inbox()),
    )

    bridge.succeed("fedlink follow --key /root/owner.key alice@mastodon.test")
    wait_for(
        "the bridge account follows alice",
        lambda: any(a["acct"] == "blog@bridge.test" for a in api("GET", f"/v1/accounts/{alice}/followers")),
    )
    api("POST", "/v1/statuses", {"status": "Hello Freenet, from Mastodon", "visibility": "public"})
    wait_for(
        "a post by a followed account lands in the Freenet inbox",
        lambda: any(e["type"] == "note" and "Hello Freenet" in e["content"] for e in inbox()),
    )

    bridge.succeed(f"fedlink delete --key /root/owner.key {second}")
    wait_for(
        "the deleted post disappears from Mastodon",
        lambda: mastodon.execute(
            f"curl -sf -H 'Authorization: Bearer {token}' https://mastodon.test/api/v1/statuses/{status['id']}"
        )[0] != 0,
    )

    api("POST", f"/v1/accounts/{blog['id']}/unfollow")
    wait_for("the bridge drops the follower", lambda: source()["followers"] == 0)

    # A claimed author account (as a mirrored Radica persona's) acting
    # through its device's outbox. The account is made by hand: the test
    # has no extracted contract.
    with subtest("an author account for a persona"):
        persona = bridge.succeed("fedlink keygen /root/persona.key").strip()
        bridge.succeed("fedlink keygen /root/app.key")
        bridge.succeed(
            "openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out /root/ada.pem"
            " && openssl pkey -in /root/ada.pem -pubout -out /root/ada.pub"
        )
        bridge.succeed("systemctl stop fedlink-bridge.service")
        bridge.succeed(
            "sqlite3 /var/lib/fedlink-bridge/fedlink.sqlite \"INSERT INTO sources"
            " (name, enabled, private_key, public_key, parent, author) VALUES ('ada', 1,"
            " CAST(readfile('/root/ada.pem') AS TEXT), CAST(readfile('/root/ada.pub') AS TEXT),"
            f" 'radica', '{persona}')\""
        )
        bridge.succeed("systemctl start fedlink-bridge.service")
        bridge.wait_for_open_port(8081)

    def portal_status():
        return json.loads(bridge.succeed(f"fedlink portal status --bridge {bridge_key} --app /root/app.key"))

    def ada_account():
        p = portal_status()["persona"] or {"accounts": []}
        return next((a for a in p["accounts"] if a["name"] == "ada"), None)

    wait_for(
        "the device registers through the client app's meta contract",
        lambda: bridge.execute(
            f"fedlink portal register --bridge {bridge_key} --app /root/app.key"
            " --persona /root/persona.key --app-path ${clientApp}"
        )[0] == 0,
    )
    wait_for("the bridge knows the device", lambda: portal_status()["persona"] is not None)
    bridge.succeed(
        f"fedlink portal request --bridge {bridge_key} --app /root/app.key '{{\"op\":\"claim_own_author\"}}'"
    )
    wait_for("the persona claims its account", lambda: (ada_account() or {}).get("claimed"))

    bridge.succeed("fedlink follow --key /root/app.key --account ada alice@mastodon.test")
    wait_for(
        "the claimed account follows alice",
        lambda: any(a["acct"] == "ada@bridge.test" for a in api("GET", f"/v1/accounts/{alice}/followers")),
    )
    wait_for(
        "the follow is listed for the device, accepted",
        lambda: any(f["accepted"] for f in (ada_account() or {}).get("following", [])),
    )
    hello = api("POST", "/v1/statuses", {"status": "Hello ada, from Mastodon", "visibility": "public"})
    note = wait_for(
        "alice's post lands in the claimed account's inbox",
        lambda: next((e for e in inbox("ada") if e["type"] == "note" and "Hello ada" in e["content"]), None),
    )
    assert note["object"] == hello["uri"], note
    assert note.get("published"), note

    bridge.succeed(f"fedlink like --key /root/app.key --account ada {note['object']}")
    wait_for(
        "alice gets the claimed account's like",
        lambda: api("GET", f"/v1/statuses/{hello['id']}")["favourites_count"] == 1,
    )
    bridge.succeed(
        f"fedlink post --key /root/app.key --account ada --in-reply-to {note['object']} '<p>Hi alice, from Freenet</p>'"
    )
    wait_for(
        "the reply shows under alice's post",
        lambda: any(
            d["account"]["acct"] == "ada@bridge.test" and "Hi alice" in d["content"]
            for d in api("GET", f"/v1/statuses/{hello['id']}/context")["descendants"]
        ),
    )
    # (Her notification of it may be filtered: Mastodon holds back
    # notifications from accounts days old.)
    reply = next(
        d for d in api("GET", f"/v1/statuses/{hello['id']}/context")["descendants"]
        if d["account"]["acct"] == "ada@bridge.test"
    )
    assert any(m["acct"] == "alice" for m in reply["mentions"]), reply
    bridge.succeed(f"fedlink unlike --key /root/app.key --account ada {note['object']}")
    wait_for(
        "the like is taken back",
        lambda: api("GET", f"/v1/statuses/{hello['id']}")["favourites_count"] == 0,
    )

    # Moves, as Mastodon's "Move to a different account" makes them: it checks
    # that the target names the old account in alsoKnownAs, fetched fresh.
    def rails(code):
        mastodon.succeed("cat > /tmp/snippet.rb <<'RUBY'\n" + code + "\nRUBY")
        return mastodon.succeed("chmod 644 /tmp/snippet.rb && /root/mastodon-rails /tmp/snippet.rb")

    def move(old, new):
        rails(
            f"m = Account.find_local!('{old}').migrations.build(acct: '{new}')\n"
            "m.save!\n"
            "MoveService.new.call(m)"
        )

    with subtest("set up bob (followed by carol) and erin on Mastodon"):
        for u in ["bob", "carol", "erin"]:
            mastodon.succeed(f"mastodon-tootctl accounts create {u} --email={u}@example.com --confirmed")
            mastodon.succeed(f"mastodon-tootctl accounts approve {u}")
        rails("Account.find_local!('carol').follow!(Account.find_local!('bob'))")

    def uri(user):
        out = rails(f"puts 'URI=' + ActivityPub::TagManager.instance.uri_for(Account.find_local!('{user}'))")
        return [l for l in out.splitlines() if l.startswith("URI=")][0][len("URI="):]

    bob_uri, alice_uri, erin_uri = uri("bob"), uri("alice"), uri("erin")

    bridge.succeed(
        f"fedlink portal request --bridge {bridge_key} --app /root/app.key"
        " '{\"op\":\"set_aliases\",\"handle\":\"@ada@bridge.test\",\"aliases\":[\"bob@mastodon.test\"]}'"
    )
    wait_for(
        "ada names bob as an alias",
        lambda: (ada_account() or {}).get("also_known_as") == [bob_uri],
    )
    bridge.succeed(
        "curl -sSf -H 'Accept: application/activity+json' https://bridge.test/users/ada"
        f" | jq -e '.alsoKnownAs == [\"{bob_uri}\"]'"
    )
    bridge.succeed("curl -sSf https://bridge.test/@ada | grep -q 'Also known as'")

    move("bob", "ada@bridge.test")
    wait_for(
        "bob's follower carol follows ada after bob moved there",
        lambda: (ada_account() or {}).get("followers") == 1,
    )

    # An account the bridge follows moves away: the bridge follows it there.
    rails("Account.find_local!('erin').aliases.create!(acct: 'alice@mastodon.test')")
    move("alice", "erin@mastodon.test")
    wait_for(
        "ada follows erin after alice moved there",
        lambda: [f for f in (ada_account() or {}).get("following", [])
                 if f["actor"] == erin_uri and f["accepted"]],
    )
    assert not any(f["actor"] == alice_uri for f in ada_account()["following"]), ada_account()
  '';
}

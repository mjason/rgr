# frozen_string_literal: true
#
# Modern OAuth 2.1 / MCP client & encrypted token manager (`Rgr::OAuth`).
# Supports:
# - RFC 9728 / RFC 8414 metadata discovery + RFC 7591 Dynamic Client Registration
# - Authorization Code + PKCE (S256) with built-in `/oauth/callback` broker
# - Device Authorization Grant (RFC 8628) & Client Credentials Grant
# - Encrypted token persistence (`.rgr/oauth_tokens.enc` via `master.key`)
# - Automatic pre-expiry token refresh & 401 retry via `Rgr::OAuth.http(name)`

module Rgr
  module OAuth
    REFRESH_LEEWAY_SECS = 60
    CALLBACK_POLL_SECS = 0.15

    class Error < StandardError; end

    # Lightweight HTTP wrapper injecting `Authorization: Bearer <token>` and
    # automatically refreshing + retrying once on HTTP 401.
    class Client
      def initialize(provider_name, default_headers: {})
        @provider_name = provider_name.to_s
        @default_headers = default_headers.is_a?(Hash) ? default_headers.dup : {}
      end

      def get(url, **opts)
        request(:get, url, **opts)
      end

      def post(url, **opts)
        request(:post, url, **opts)
      end

      def put(url, **opts)
        request(:put, url, **opts)
      end

      def patch(url, **opts)
        request(:patch, url, **opts)
      end

      def delete(url, **opts)
        request(:delete, url, **opts)
      end

      def request(verb, url, headers: {}, **opts)
        token = Rgr::OAuth.access_token(@provider_name)
        resp = perform_request(verb, url, token, headers, opts)
        if resp.code == 401 && Rgr::OAuth.refreshable?(@provider_name)
          Rgr.logger.with_tag("oauth").info("401 received; refreshing token", provider: @provider_name)
          fresh = Rgr::OAuth.access_token(@provider_name, force_refresh: true)
          resp = perform_request(verb, url, fresh, headers, opts)
        end
        resp
      end

      private

      def perform_request(verb, url, token, extra_headers, opts)
        merged = @default_headers.merge(extra_headers || {})
        merged["Authorization"] = "Bearer #{token}"
        HTTP.headers(merged).request(verb, url, opts)
      end
    end

    @refreshing = {}

    class << self
      attr_writer :rgr_dir

      def on_watch_callback(&block)
        @watch_hook = block
      end

      def rgr_dir
        return @rgr_dir if @rgr_dir && !@rgr_dir.to_s.empty?
        if defined?(Rgr::Agent) && Rgr::Agent.respond_to?(:rgr_dir)
          Rgr::Agent.rgr_dir
        else
          File.expand_path(".rgr")
        end
      end

      def callback_url
        _default_callback_url
      end

      def generate_pkce
        verifier = _random_urlsafe(32)
        challenge = Base64.urlsafe_encode64(Digest::SHA256.digest(verifier), padding: false)
        [verifier, challenge]
      end

      def configure(
        name,
        token_url:,
        authorize_url: nil,
        client_id: nil,
        client_secret: nil,
        scopes: [],
        redirect_uri: nil,
        resource: nil,
        device_authorization_url: nil,
        extra_auth_params: {},
        extra_token_params: {},
        auth_method: "client_secret_post"
      )
        key = normalize_name(name)
        patch = {
          "name" => key,
          "token_url" => token_url.to_s,
          "authorize_url" => authorize_url ? authorize_url.to_s : nil,
          "client_id" => client_id ? client_id.to_s : nil,
          "client_secret" => client_secret ? client_secret.to_s : nil,
          "scopes" => normalize_scopes(scopes),
          "redirect_uri" => redirect_uri ? redirect_uri.to_s : nil,
          "resource" => resource ? resource.to_s : nil,
          "device_authorization_url" => device_authorization_url ? device_authorization_url.to_s : nil,
          "extra_auth_params" => stringify_hash(extra_auth_params),
          "extra_token_params" => stringify_hash(extra_token_params),
          "auth_method" => auth_method.to_s,
          "updated_at" => Time.now.to_i
        }
        entry = mutate_store("op" => "upsert_provider", "key" => key, "patch" => patch)
        Rgr.logger.with_tag("oauth").info("configured provider", provider: key, has_client_id: !entry["client_id"].to_s.empty?)
        sanitize_provider(key, entry)
      end

      # Auto-discover OAuth 2.1 / MCP endpoints (RFC 9728 + RFC 8414) and run
      # RFC 7591 Dynamic Client Registration when `client_id` is omitted.
      def discover(
        resource_url,
        name: nil,
        redirect_uri: nil,
        client_name: "RgR Agent",
        scopes: nil,
        client_id: nil,
        client_secret: nil
      )
        uri = URI.parse(resource_url.to_s)
        raise ArgumentError, "invalid resource_url: #{resource_url}" unless uri.scheme && uri.host

        provider_key = normalize_name(name || uri.host.split(".").first || "oauth")
        origin = build_origin(uri)
        log = Rgr.logger.with_tag("oauth")
        log.info("discovering OAuth metadata", provider: provider_key, resource: resource_url.to_s)

        # 1. RFC 9728 Protected Resource Metadata
        prm = fetch_protected_resource_metadata(resource_url.to_s, uri, origin)
        auth_servers = prm && prm["authorization_servers"].is_a?(Array) ? prm["authorization_servers"] : []
        auth_base = auth_servers.first ? auth_servers.first.to_s.sub(%r{/+\z}, "") : origin

        # 2. RFC 8414 Authorization Server Metadata (with OIDC fallback)
        asm = fetch_auth_server_metadata(auth_base)
        unless asm && asm["token_endpoint"]
          raise Error, "OAuth metadata discovery failed for #{resource_url} (no token_endpoint found at #{auth_base})"
        end

        cb_url = redirect_uri || _default_callback_url
        if cb_url.nil? || cb_url.empty?
          # Ensure a loopback callback listener is active so DCR gets a valid redirect_uri.
          probe_state = _random_urlsafe(16)
          cb_url = _register_callback(probe_state)
          _cancel_callback(probe_state)
        end

        resolved_scopes =
          if !scopes.nil?
            normalize_scopes(scopes)
          elsif prm && prm["scopes_supported"].is_a?(Array)
            normalize_scopes(prm["scopes_supported"])
          elsif asm["scopes_supported"].is_a?(Array)
            normalize_scopes(asm["scopes_supported"])
          else
            []
          end

        reg_client_id = client_id
        reg_client_secret = client_secret
        auth_method = client_secret ? "client_secret_post" : "none"

        # 3. RFC 7591 Dynamic Client Registration when needed
        if (reg_client_id.nil? || reg_client_id.to_s.empty?) && asm["registration_endpoint"]
          reg_resp = dynamic_register(
            asm["registration_endpoint"].to_s,
            client_name: client_name.to_s,
            redirect_uri: cb_url,
            scopes: resolved_scopes
          )
          reg_client_id = reg_resp["client_id"]
          reg_client_secret = reg_resp["client_secret"] if reg_resp["client_secret"]
          auth_method = reg_resp["token_endpoint_auth_method"] || (reg_client_secret ? "client_secret_post" : "none")
          log.info("dynamic client registration succeeded", provider: provider_key)
        end

        configure(
          provider_key,
          authorize_url: asm["authorization_endpoint"],
          token_url: asm["token_endpoint"],
          device_authorization_url: asm["device_authorization_endpoint"],
          client_id: reg_client_id,
          client_secret: reg_client_secret,
          scopes: resolved_scopes,
          redirect_uri: cb_url,
          resource: (prm && prm["resource"]) || resource_url.to_s,
          auth_method: auth_method
        )
      end

      def authorize_url(name, scopes: nil, extra_params: {}, redirect_uri: nil)
        key = normalize_name(name)
        store = load_store
        entry = fetch_provider!(store, key)
        auth_ep = entry["authorize_url"]
        raise Error, "provider `#{key}` has no authorize_url configured" if auth_ep.nil? || auth_ep.empty?

        state = _random_urlsafe(24)
        verifier, challenge = generate_pkce
        registered_cb = _register_callback(state)
        cb_url = (redirect_uri || entry["redirect_uri"] || registered_cb).to_s

        scope_list = scopes.nil? ? Array(entry["scopes"]) : normalize_scopes(scopes)
        params = {
          "response_type" => "code",
          "client_id" => entry["client_id"].to_s,
          "redirect_uri" => cb_url,
          "state" => state,
          "code_challenge" => challenge,
          "code_challenge_method" => "S256"
        }
        params["scope"] = scope_list.join(" ") unless scope_list.empty?
        params["resource"] = entry["resource"] if entry["resource"] && !entry["resource"].empty?
        (entry["extra_auth_params"] || {}).each { |k, v| params[k.to_s] = v.to_s }
        (extra_params || {}).each { |k, v| params[k.to_s] = v.to_s }

        now = Time.now.to_i
        mutate_store(
          "op" => "put_pending",
          "state" => state,
          "cutoff" => now - 900,
          "flow" => {
            "provider" => key,
            "code_verifier" => verifier,
            "redirect_uri" => cb_url,
            "created_at" => now
          }
        )

        sep = auth_ep.include?("?") ? "&" : "?"
        url = "#{auth_ep}#{sep}#{URI.encode_www_form(params)}"
        { url: url, state: state, redirect_uri: cb_url }
      end

      def await_callback(name, state:, timeout: 300, cancel: nil)
        key = normalize_name(name)
        deadline = Time.now.to_f + timeout.to_f
        payload = nil

        while Time.now.to_f < deadline
          if cancel && cancel.cancelled?
            _cancel_callback(state.to_s)
            raise Rgr::Loop::CancelledError, "OAuth authorization cancelled for `#{key}`"
          end
          raw = _poll_callback(state.to_s)
          if raw
            payload = JSON.parse(raw)
            break
          end
          sleep_nonblocking(CALLBACK_POLL_SECS, cancel: cancel)
        end

        if cancel && cancel.cancelled?
          _cancel_callback(state.to_s)
          raise Rgr::Loop::CancelledError, "OAuth authorization cancelled for `#{key}`"
        end

        unless payload
          _cancel_callback(state.to_s)
          raise Error, "OAuth authorization timed out after #{timeout}s for `#{key}`"
        end

        if payload["error"]
          desc = payload["error_description"] ? ": #{payload['error_description']}" : ""
          raise Error, "OAuth authorization failed for `#{key}` (#{payload['error']}#{desc})"
        end

        code = payload["code"].to_s
        raise Error, "OAuth callback for `#{key}` did not contain an authorization code" if code.empty?

        exchange_code!(key, code: code, state: state.to_s)
      end

      # Manual fallback: accept either the full redirected URL or a bare `code`.
      def complete_callback(name, callback_url_or_code, state: nil)
        key = normalize_name(name)
        raw = callback_url_or_code.to_s.strip
        code = raw
        parsed_state = state ? state.to_s : nil

        if raw.include?("://") || raw.include?("code=")
          query = raw.include?("?") ? raw.split("?", 2).last : raw
          params = parse_query(query)
          if params["error"]
            desc = params["error_description"] ? ": #{params['error_description']}" : ""
            raise Error, "OAuth authorization failed (#{params['error']}#{desc})"
          end
          code = params["code"].to_s
          parsed_state ||= params["state"]
        end

        raise Error, "no authorization code found in callback input" if code.empty?
        _cancel_callback(parsed_state) if parsed_state
        exchange_code!(key, code: code, state: parsed_state)
      end

      # Non-blocking authorization starter for interactive Agent turns (`code_eval` / Concerns).
      # Generates the PKCE authorization URL, registers `/oauth/callback`, hands off
      # background callback waiting to the persistent Main Agent VM (which exchanges
      # the token, publishes `"oauth:authorized"`, and optionally calls `trigger_turn`),
      # and returns `{ url:, state:, redirect_uri: }` immediately so the AI can present
      # the URL (e.g. via `ui.emit_card` and/or Markdown link) and finish its turn.
      def start_auth(
        name,
        scopes: nil,
        extra_params: {},
        redirect_uri: nil,
        timeout: 600,
        auto_resume: true,
        resume_prompt: nil
      )
        key = normalize_name(name)
        info = authorize_url(key, scopes: scopes, extra_params: extra_params, redirect_uri: redirect_uri)
        if @watch_hook
          @watch_hook.call(
            provider: key,
            state: info[:state],
            timeout: timeout.to_i,
            auto_resume: !!auto_resume,
            resume_prompt: resume_prompt ? resume_prompt.to_s : nil
          )
        elsif defined?(Rgr::Loop) && Rgr::Loop.respond_to?(:running?) && Rgr::Loop.running?
          Rgr::Loop.spawn(cancel: nil) do
            begin
              status = await_callback(key, state: info[:state], timeout: timeout)
              Rgr::Bus.publish("oauth:authorized", { provider: key, status: status }, source: "Rgr::OAuth") if defined?(Rgr::Bus)
            rescue StandardError => e
              Rgr.logger.with_tag("oauth").warn("background auth failed", provider: key, error: e.message)
              Rgr::Bus.publish("oauth:failed", { provider: key, error: e.message }, source: "Rgr::OAuth") if defined?(Rgr::Bus)
            end
          end
        end
        info
      end

      def authorize!(name, scopes: nil, timeout: 300, extra_params: {}, redirect_uri: nil)
        info = authorize_url(name, scopes: scopes, extra_params: extra_params, redirect_uri: redirect_uri)
        yield info if block_given?
        await_callback(name, state: info[:state], timeout: timeout)
      end

      def client_credentials!(name, scopes: nil)
        key = normalize_name(name)
        store = load_store
        entry = fetch_provider!(store, key)
        scope_list = scopes.nil? ? Array(entry["scopes"]) : normalize_scopes(scopes)
        form = { "grant_type" => "client_credentials" }
        form["scope"] = scope_list.join(" ") unless scope_list.empty?
        token_data = post_token_request(entry, form)
        persist_token!(key, token_data)
      end

      def device_authorize!(name, scopes: nil, timeout: 300)
        key = normalize_name(name)
        store = load_store
        entry = fetch_provider!(store, key)
        dev_ep = entry["device_authorization_url"]
        raise Error, "provider `#{key}` has no device_authorization_url configured" if dev_ep.nil? || dev_ep.empty?

        scope_list = scopes.nil? ? Array(entry["scopes"]) : normalize_scopes(scopes)
        form = { "client_id" => entry["client_id"].to_s }
        form["scope"] = scope_list.join(" ") unless scope_list.empty?

        resp = HTTP.headers("Accept" => "application/json").post(dev_ep, form: form)
        unless resp.status.success?
          raise Error, "device authorization failed (HTTP #{resp.code}): #{resp.to_s[0, 300]}"
        end
        data = JSON.parse(resp.to_s)
        info = {
          device_code: data["device_code"].to_s,
          user_code: data["user_code"].to_s,
          verification_uri: (data["verification_uri"] || data["verification_url"]).to_s,
          verification_uri_complete: data["verification_uri_complete"],
          expires_in: (data["expires_in"] || timeout).to_i,
          interval: [data["interval"].to_i, 5].max
        }
        yield info if block_given?

        interval = info[:interval].to_f
        deadline = Time.now.to_f + [timeout.to_f, info[:expires_in].to_f].min

        while Time.now.to_f < deadline
          sleep_nonblocking(interval)
          poll_form = {
            "grant_type" => "urn:ietf:params:oauth:grant-type:device_code",
            "device_code" => info[:device_code],
            "client_id" => entry["client_id"].to_s
          }
          token_resp = post_token_raw(entry, poll_form)
          body = parse_json_safe(token_resp.to_s)
          if token_resp.status.success? && body["access_token"]
            return persist_token!(key, body)
          end
          err = body["error"].to_s
          case err
          when "authorization_pending"
            next
          when "slow_down"
            interval += 5.0
            next
          when "expired_token", "access_denied"
            raise Error, "device authorization failed for `#{key}`: #{err}"
          else
            raise Error, "device token poll failed (HTTP #{token_resp.code}): #{token_resp.to_s[0, 300]}"
          end
        end

        raise Error, "device authorization timed out for `#{key}`"
      end

      def access_token(name, force_refresh: false)
        key = normalize_name(name)
        # Serialize concurrent refresh calls on the same provider inside Fibers.
        while @refreshing[key]
          sleep_nonblocking(0.05)
        end

        store = load_store
        entry = fetch_provider!(store, key)
        tok = entry["token"]
        raise Error, "provider `#{key}` is not authorized yet" unless tok.is_a?(Hash) && tok["access_token"]

        exp = tok["expires_at"]
        needs_refresh = force_refresh || (exp && Time.now.to_i >= (exp.to_i - REFRESH_LEEWAY_SECS))
        return tok["access_token"].to_s unless needs_refresh

        refresh_tok = tok["refresh_token"].to_s
        if refresh_tok.empty?
          if force_refresh || (exp && Time.now.to_i >= exp.to_i)
            raise Error, "access token for `#{key}` expired and no refresh_token is available; re-authorize via Rgr::OAuth.authorize!(:#{key})"
          end
          return tok["access_token"].to_s
        end

        @refreshing[key] = true
        begin
          Rgr.logger.with_tag("oauth").info("refreshing access token", provider: key)
          form = {
            "grant_type" => "refresh_token",
            "refresh_token" => refresh_tok
          }
          token_data = post_token_request(entry, form)
          # Preserve existing refresh_token if the server didn't rotate it.
          token_data["refresh_token"] ||= refresh_tok
          persist_token!(key, token_data)
          token_data["access_token"].to_s
        ensure
          @refreshing.delete(key)
        end
      end

      def http(name, headers: {})
        Client.new(normalize_name(name), default_headers: headers)
      end

      def configured?(name)
        key = normalize_name(name)
        store = load_store
        providers = store["providers"]
        providers.is_a?(Hash) && providers.key?(key)
      end

      def authorized?(name)
        key = normalize_name(name)
        store = load_store
        entry = store.dig("providers", key)
        tok = entry.is_a?(Hash) ? entry["token"] : nil
        tok.is_a?(Hash) && !tok["access_token"].to_s.empty?
      end

      def refreshable?(name)
        key = normalize_name(name)
        store = load_store
        entry = store.dig("providers", key)
        tok = entry.is_a?(Hash) ? entry["token"] : nil
        tok.is_a?(Hash) && !tok["refresh_token"].to_s.empty?
      end

      def status(name)
        key = normalize_name(name)
        store = load_store
        entry = store.dig("providers", key)
        return nil unless entry.is_a?(Hash)
        sanitize_provider(key, entry)
      end

      def list
        store = load_store
        providers = store["providers"]
        return [] unless providers.is_a?(Hash)
        providers.keys.sort.map { |k| sanitize_provider(k, providers[k]) }
      end

      # Remove stored tokens for a provider while keeping its client configuration.
      def revoke(name)
        key = normalize_name(name)
        had = !!mutate_store("op" => "revoke_token", "key" => key)
        Rgr.logger.with_tag("oauth").info("revoked local tokens", provider: key) if had
        had
      end

      # Remove both provider configuration and tokens completely.
      def delete(name)
        key = normalize_name(name)
        removed = !!mutate_store("op" => "delete_provider", "key" => key)
        Rgr.logger.with_tag("oauth").info("deleted provider", provider: key) if removed
        removed
      end

      private

      def normalize_name(name)
        n = name.to_s.strip.downcase
        raise ArgumentError, "OAuth provider name cannot be empty" if n.empty?
        n
      end

      def normalize_scopes(scopes)
        case scopes
        when String
          scopes.split(/\s+/).reject(&:empty?)
        when Array
          scopes.map(&:to_s).map(&:strip).reject(&:empty?)
        else
          []
        end
      end

      def stringify_hash(hash)
        return {} unless hash.is_a?(Hash)
        out = {}
        hash.each { |k, v| out[k.to_s] = v.to_s }
        out
      end

      def load_store
        raw = _load_store_json(rgr_dir)
        parsed = JSON.parse(raw)
        parsed.is_a?(Hash) ? parsed : {}
      end

      def mutate_store(op_hash)
        raw = _mutate_store_json(rgr_dir, JSON.generate(op_hash))
        JSON.parse(raw)
      end

      def fetch_provider!(store, key)
        entry = store.dig("providers", key)
        raise Error, "unknown OAuth provider `#{key}` (call Rgr::OAuth.configure or Rgr::OAuth.discover first)" unless entry.is_a?(Hash)
        entry
      end

      def exchange_code!(key, code:, state:)
        store = load_store
        entry = fetch_provider!(store, key)
        flow = state ? mutate_store("op" => "take_pending", "state" => state) : nil
        flow = nil unless flow.is_a?(Hash)

        form = {
          "grant_type" => "authorization_code",
          "code" => code
        }
        cb = (flow && flow["redirect_uri"]) || entry["redirect_uri"] || _default_callback_url
        form["redirect_uri"] = cb.to_s if cb && !cb.to_s.empty?
        form["code_verifier"] = flow["code_verifier"].to_s if flow && flow["code_verifier"]
        form["resource"] = entry["resource"].to_s if entry["resource"] && !entry["resource"].empty?

        token_data = post_token_request(entry, form)
        persist_token!(key, token_data)
      end

      def post_token_raw(entry, form)
        params = (entry["extra_token_params"] || {}).merge(form)
        headers = { "Accept" => "application/json" }
        client_id = entry["client_id"].to_s
        client_secret = entry["client_secret"].to_s
        method = entry["auth_method"].to_s

        if method == "client_secret_basic" && !client_id.empty? && !client_secret.empty?
          creds = Base64.strict_encode64("#{client_id}:#{client_secret}")
          headers["Authorization"] = "Basic #{creds}"
        else
          params["client_id"] = client_id unless client_id.empty?
          params["client_secret"] = client_secret unless client_secret.empty?
        end

        HTTP.headers(headers).post(entry["token_url"].to_s, form: params)
      end

      def post_token_request(entry, form)
        resp = post_token_raw(entry, form)
        data = parse_json_safe(resp.to_s)
        unless resp.status.success? && data["access_token"]
          err = data["error"] ? "#{data['error']} #{data['error_description']}".strip : resp.to_s[0, 300]
          raise Error, "OAuth token exchange failed (HTTP #{resp.code}): #{err}"
        end
        data
      end

      def persist_token!(key, token_data)
        store = load_store
        entry = fetch_provider!(store, key)
        now = Time.now.to_i
        expires_in = token_data["expires_in"]
        expires_at = expires_in ? (now + expires_in.to_i) : nil

        token_obj = {
          "access_token" => token_data["access_token"].to_s,
          "refresh_token" => token_data["refresh_token"] ? token_data["refresh_token"].to_s : nil,
          "token_type" => (token_data["token_type"] || "Bearer").to_s,
          "scope" => token_data["scope"] ? token_data["scope"].to_s : Array(entry["scopes"]).join(" "),
          "id_token" => token_data["id_token"] ? token_data["id_token"].to_s : nil,
          "obtained_at" => now,
          "expires_at" => expires_at
        }
        updated = mutate_store("op" => "set_token", "key" => key, "token" => token_obj)
        Rgr.logger.with_tag("oauth").info("saved encrypted token", provider: key, expires_at: expires_at)
        sanitize_provider(key, updated)
      end

      def sanitize_provider(key, entry)
        tok = entry["token"].is_a?(Hash) ? entry["token"] : nil
        now = Time.now.to_i
        exp = tok && tok["expires_at"] ? tok["expires_at"].to_i : nil
        expired = exp ? (now >= exp) : false
        {
          name: key,
          authorize_url: entry["authorize_url"],
          token_url: entry["token_url"],
          redirect_uri: entry["redirect_uri"],
          resource: entry["resource"],
          scopes: Array(entry["scopes"]),
          has_client_id: !entry["client_id"].to_s.empty?,
          authorized: !!(tok && !tok["access_token"].to_s.empty?),
          has_refresh_token: !!(tok && !tok["refresh_token"].to_s.empty?),
          token_type: tok && tok["token_type"],
          expires_at: exp,
          expires_in: exp ? [exp - now, 0].max : nil,
          expired: expired
        }
      end

      def build_origin(uri)
        default_port = (uri.scheme == "https" && uri.port == 443) || (uri.scheme == "http" && uri.port == 80)
        port_part = uri.port && !default_port ? ":#{uri.port}" : ""
        "#{uri.scheme}://#{uri.host}#{port_part}"
      end

      def fetch_protected_resource_metadata(resource_url, uri, origin)
        # First probe resource URL for RFC 9728 `WWW-Authenticate: Bearer resource_metadata="..."`
        begin
          probe = HTTP.headers("Accept" => "application/json").get(resource_url)
          www_auth = probe.headers["www-authenticate"] || probe.headers["WWW-Authenticate"]
          if www_auth && www_auth.to_s =~ /resource_metadata="([^"]+)"/
            meta = get_json_or_nil($1)
            return meta if meta
          end
        rescue StandardError
          nil
        end

        path_suffix = uri.path.to_s.sub(%r{\A/+}, "")
        candidates = []
        candidates << "#{origin}/.well-known/oauth-protected-resource/#{path_suffix}" unless path_suffix.empty?
        candidates << "#{origin}/.well-known/oauth-protected-resource"
        candidates.each do |u|
          meta = get_json_or_nil(u)
          return meta if meta
        end
        nil
      end

      def fetch_auth_server_metadata(auth_base)
        uri = URI.parse(auth_base)
        origin = build_origin(uri)
        path = uri.path.to_s.sub(%r{\A/+}, "").sub(%r{/+\z}, "")
        candidates =
          if path.empty?
            [
              "#{origin}/.well-known/oauth-authorization-server",
              "#{origin}/.well-known/openid-configuration"
            ]
          else
            [
              "#{origin}/.well-known/oauth-authorization-server/#{path}",
              "#{origin}/.well-known/openid-configuration/#{path}",
              "#{auth_base}/.well-known/openid-configuration",
              "#{origin}/.well-known/oauth-authorization-server"
            ]
          end
        candidates.each do |u|
          meta = get_json_or_nil(u)
          return meta if meta && meta["token_endpoint"]
        end
        nil
      end

      def dynamic_register(reg_url, client_name:, redirect_uri:, scopes:)
        payload = {
          client_name: client_name,
          redirect_uris: [redirect_uri],
          grant_types: %w[authorization_code refresh_token],
          response_types: ["code"],
          token_endpoint_auth_method: "none"
        }
        payload[:scope] = scopes.join(" ") unless scopes.empty?
        resp = HTTP.headers("Accept" => "application/json").post(reg_url, json: payload)
        unless resp.status.success?
          raise Error, "OAuth dynamic client registration failed (HTTP #{resp.code}): #{resp.to_s[0, 300]}"
        end
        data = JSON.parse(resp.to_s)
        raise Error, "OAuth DCR response missing client_id" unless data["client_id"]
        data
      end

      def get_json_or_nil(url)
        resp = HTTP.headers("Accept" => "application/json").get(url)
        return nil unless resp.status.success?
        parsed = JSON.parse(resp.to_s)
        parsed.is_a?(Hash) ? parsed : nil
      rescue StandardError
        nil
      end

      def parse_json_safe(str)
        parsed = JSON.parse(str)
        parsed.is_a?(Hash) ? parsed : {}
      rescue StandardError
        {}
      end

      def parse_query(query)
        out = {}
        URI.decode_www_form(query.to_s).each { |k, v| out[k.to_s] = v.to_s }
        out
      rescue StandardError
        {}
      end

      def sleep_nonblocking(secs, cancel: nil)
        if defined?(Rgr::Loop) && Rgr::Loop.respond_to?(:running?) && Rgr::Loop.running?
          ms = [(secs.to_f * 1000).to_i, 10].max
          Rgr::Loop.sleep(ms, cancel: cancel)
        else
          Kernel.sleep(secs)
        end
      end
    end
  end
end

# frozen_string_literal: true
#
# rgr Project RSI Agent Entrypoint
#
# Inherits from the built-in `Rgr::Agent::Base` kernel (embedded inside `rgr`).
# Inspect any built-in kernel class or method directly from Ruby:
#   Rgr::Source.list
#   Rgr::Source.method_source("Rgr::Agent::Base#setup_ui")
#   Rgr::Docs.read("agent")

class Agent < Rgr::Agent::Base
  # Rails-style declarative metaprogramming DSL:
  #
  #   command "/ping", desc: "Health check" do |_args, _sid, _session|
  #     "pong!"
  #   end
  #
  #   slot :sidebar, id: "project_widget", title: "Project", order: 30 do |session|
  #     card(title: "Status", compact: true) { text("Ready", muted: true) }
  #   end
  #
  #   action "project:refresh" do |params, sid|
  #     ui.toast("Refreshed!", level: :success)
  #   end
  #
  #   every 60_000, name: "background_poll", immediate: false do |timer|
  #     # Non-blocking Fiber background job (safe for HTTP.get / ui.render_slot)
  #   end
  #
  #   before_turn { |sid, session, text| ... }
  #   after_turn  { |sid, session, text, stop_reason| ... }
  #   eval_helper(:my_helper) { |*args| ... }
  #   prompt_section("Project Conventions") { |_session| "- ..." }
  #
  # Or override any `Rgr::Agent::Base` lifecycle method with `super`:
  #   def setup_ui
  #     super
  #   end
end

# Auto-load modular RSI extensions from `.rgr/patches/*.rb` (isolated on error).
Rgr::Agent.load_patches!

# Boot the agent event loop.
Agent.run!

# frozen_string_literal: true
#
# rgr Project RSI Agent Entrypoint (`class Agent < Rgr::Agent::Base`)
#
# Build modular capabilities in `.rgr/concerns/<name>.rb` using `Rgr::Agent::Concern`:
#   module MyFeature
#     extend Rgr::Agent::Concern
#
#     included do
#       command "/ping", desc: "Health check" do |_args| "pong!" end
#       # slot / action / every / cron / on / before_turn / eval_helper / prompt_section
#     end
#   end
#
# Then mix them into `Agent` below with `require_relative` + `include`.
# Docs & kernel source: `Rgr::Docs.read("agent")`, `Rgr::Source.list`.

class Agent < Rgr::Agent::Base
  # include MyFeature
end

Rgr::Agent.load_patches!
Agent.run!

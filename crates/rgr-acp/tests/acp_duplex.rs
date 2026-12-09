use std::thread;

use rgr_acp::{AcpEndpoint, AcpModule};
use rgr_mruby::Vm;
use rgr_rt::RtModule;
use rgr_std::{HostBridge, StdModule};

fn boot_vm(bridge: &HostBridge, endpoint: AcpEndpoint) -> Vm {
    bridge.begin_boot();
    let vm = Vm::new().expect("open mruby VM");
    vm.mount(&StdModule::new(bridge.clone()))
        .expect("mount StdModule");
    vm.mount(&RtModule).expect("mount RtModule");
    vm.mount(&AcpModule::new(endpoint))
        .expect("mount AcpModule");
    vm
}

#[test]
fn two_thread_duplex_acp_prompt_streaming_permission_and_cancel() {
    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();

    // Thread 2: mruby Agent VM (ACP Server)
    let agent_thread = thread::spawn(move || {
        let bridge = HostBridge::new();
        let vm = boot_vm(&bridge, agent_ep);
        vm.eval(
            r#"
            Rgr::Loop.run do
              agent = Rgr::Acp::Agent.new
              agent.on_prompt do |params, cancel|
                sid = params["sessionId"]
                text = params["prompt"][0]["text"]

                if text == "long"
                  10.times do |i|
                    break if cancel.cancelled?
                    agent.send_text_chunk(sid, "tick-#{i} ")
                    Rgr::Loop.sleep(25)
                  end
                  { stopReason: cancel.cancelled? ? "cancelled" : "end_turn" }
                else
                  agent.send_thought_chunk(sid, "thinking...")
                  agent.send_tool_call(sid, tool_call_id: "tc-1", title: "Run echo", kind: "execute", status: "pending")

                  perm = agent.request_permission(
                    sid,
                    tool_call: { toolCallId: "tc-1", title: "Run echo" },
                    options: [{ optionId: "allow", name: "Allow", kind: "allow_once" }]
                  )
                  unless perm["outcome"]["optionId"] == "allow"
                    raise "expected allow permission, got #{perm.inspect}"
                  end

                  agent.send_tool_call_update(sid, tool_call_id: "tc-1", status: "completed", raw_output: "ok")
                  agent.send_text_chunk(sid, "Echo: #{text}")
                  { stopReason: "end_turn" }
                end
              end
              agent.serve
            end
            "#,
        )
        .unwrap_or_else(|e| panic!("agent VM failed:\n{}", e.format_with_backtrace()));
    });

    // Thread 1: mruby Client VM (TUI ACP Client)
    let client_bridge = HostBridge::new();
    let client_vm = boot_vm(&client_bridge, client_ep);
    let out = client_vm
        .eval(
            r#"
            Rgr::Loop.run do
              updates = []
              perm_requests = []

              client = Rgr::Acp::Client.new
              client.on_update { |p| updates << p["update"] }
              client.on_permission_request do |p|
                perm_requests << p["toolCall"]["toolCallId"]
                { outcome: { outcome: "selected", optionId: "allow" } }
              end
              client.start

              init_res = client.initialize_agent
              raise "bad protocolVersion" unless init_res["protocolVersion"] == 1
              raise "bad agent name" unless init_res["agentInfo"]["name"] == "rgr"

              sess = client.new_session(cwd: "/tmp")
              sid = sess["sessionId"]

              # 1. Standard prompt with streamed thought + tool_call + bidirectional permission + text chunk
              res1 = client.prompt(sid, "hello acp")
              raise "bad stopReason: #{res1.inspect}" unless res1["stopReason"] == "end_turn"
              raise "missing perm request" unless perm_requests == ["tc-1"]

              kinds = updates.map { |u| u["sessionUpdate"] }
              raise "bad update kinds: #{kinds.inspect}" unless kinds == [
                "agent_thought_chunk",
                "tool_call",
                "tool_call_update",
                "agent_message_chunk"
              ]
              raise "bad message text" unless updates.last["content"]["text"] == "Echo: hello acp"

              # 2. Long streaming prompt cancelled mid-flight via session/cancel
              prompt_task = Rgr::Loop.spawn { client.prompt(sid, "long") }
              Rgr::Loop.sleep(55)
              client.cancel(sid)
              res2 = prompt_task.await
              raise "expected cancelled stopReason, got #{res2.inspect}" unless res2["stopReason"] == "cancelled"

              client.close
              "acp_duplex_ok"
            end
            "#,
        )
        .unwrap_or_else(|e| panic!("client VM failed:\n{}", e.format_with_backtrace()));

    assert_eq!(out.to_string_lossy().as_deref(), Some("acp_duplex_ok"));
    agent_thread.join().expect("agent thread exited cleanly");
}

#[test]
fn acp_endpoint_survives_agent_vm_hot_reboot() {
    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();

    // Thread 2: Supervisor loop around Agent VM that reboots once mid-session!
    let agent_thread = thread::spawn(move || {
        let bridge = HostBridge::new();
        let script = r#"
            Rgr::Loop.run do
              agent = Rgr::Acp::Agent.new
              agent.on_custom_request do |method, _params|
                if method == "_rgr/status"
                  { boot: Rgr::Host.boot_count, state: Rgr::Host.restored_state }
                else
                  raise Rgr::Acp::RpcError.new(Rgr::Acp::METHOD_NOT_FOUND, "unknown")
                end
              end
              agent.on_custom_notification do |method, params|
                if method == "_rgr/reboot"
                  agent.notify("_rgr/rebooting", { from_boot: Rgr::Host.boot_count })
                  Rgr::Host.reboot!(state: params)
                end
              end
              agent.notify("_rgr/ready", { boot: Rgr::Host.boot_count })
              agent.serve
            end
        "#;

        loop {
            let vm = boot_vm(&bridge, agent_ep.clone());
            let res = vm.eval(script);
            drop(vm); // cleanly releases AcpEndpoint rx lock before next VM boots!

            if let Some(req) = bridge.take_reboot_request() {
                bridge.set_restored_state(Some(req.state));
                continue;
            }
            res.unwrap_or_else(|e| {
                panic!("agent reboot VM failed:\n{}", e.format_with_backtrace())
            });
            break;
        }
    });

    // Thread 1: Client stays connected across Agent VM reboot!
    let client_bridge = HostBridge::new();
    let client_vm = boot_vm(&client_bridge, client_ep);
    let out = client_vm
        .eval(
            r#"
            Rgr::Loop.run do
              ready_promises = { 1 => Rgr::Loop::Promise.new, 2 => Rgr::Loop::Promise.new }
              rebooting_seen = false

              client = Rgr::Acp::Client.new
              client.on_notification do |method, params|
                if method == "_rgr/ready"
                  p = ready_promises[params["boot"]]
                  p.resolve(true) if p
                elsif method == "_rgr/rebooting"
                  rebooting_seen = true
                end
              end
              client.start

              ready_promises[1].await
              s1 = client.request("_rgr/status")
              raise "expected boot 1, got #{s1.inspect}" unless s1["boot"] == 1

              # Trigger Agent VM hot-reboot while preserving context!
              client.notify("_rgr/reboot", { session: "abc", turn: 5 })
              ready_promises[2].await

              s2 = client.request("_rgr/status")
              raise "expected rebooting notification" unless rebooting_seen
              raise "expected boot 2 with restored state, got #{s2.inspect}" unless s2["boot"] == 2 && s2["state"]["turn"] == 5

              client.close
              "acp_reboot_ok"
            end
            "#,
        )
        .unwrap_or_else(|e| panic!("client reboot test failed:\n{}", e.format_with_backtrace()));

    assert_eq!(out.to_string_lossy().as_deref(), Some("acp_reboot_ok"));
    agent_thread.join().expect("agent thread exited cleanly");
}

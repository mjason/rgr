use std::thread;

use rgr_acp::{AcpEndpoint, AcpModule};
use rgr_mruby::Vm;
use rgr_rt::{RtModule, TuiInput};
use rgr_std::{HostBridge, StdModule};
use rgr_tui::{TuiModule, TuiSession};

#[test]
fn renders_declarative_tree_overlay_and_cjk_display_width() {
    let (session, _input) = TuiSession::headless(50, 12);
    let vm = Vm::new().expect("open mruby VM");
    vm.mount(&StdModule::default()).expect("mount StdModule");
    vm.mount(&RtModule).expect("mount RtModule");
    vm.mount(&TuiModule::new(session.clone()))
        .expect("mount TuiModule");

    let out = vm
        .eval(
            r#"
            raise "bad size" unless Rgr::Tui.size == [50, 12]
            raise "bad CJK width" unless Rgr::Tui.display_width("中文ab") == 6

            Rgr::Tui.render({
              type: :overlay,
              modal_width_pct: 60,
              modal_height_pct: 40,
              base: {
                type: :vstack,
                children: [
                  { type: :text, content: "HEADER_LINE", style: { fg: :cyan, bold: true }, height: 1 },
                  {
                    type: :list,
                    title: "Items",
                    border: :rounded,
                    items: ["alpha", "beta"],
                    selected: 1,
                    highlight_symbol: "> ",
                    flex: 1
                  },
                  {
                    type: :input,
                    title: "Prompt",
                    text: "第一行\n你好",
                    cursor_row: 1,
                    cursor: 4,
                    scroll: 0,
                    height: 4
                  }
                ]
              },
              modal: {
                type: :paragraph,
                title: "Confirm",
                border: :rounded,
                content: "Approve tool?"
              }
            })
            "rendered"
            "#,
        )
        .unwrap_or_else(|e| panic!("tui render test failed:\n{}", e.format_with_backtrace()));

    assert_eq!(out.to_string_lossy().as_deref(), Some("rendered"));
    let screen = session.headless_buffer_lines().join("\n");
    assert!(
        screen.contains("HEADER_LINE"),
        "missing header in screen:\n{screen}"
    );
    assert!(
        screen.contains("Approve tool?"),
        "missing overlay modal in screen:\n{screen}"
    );
    assert!(
        screen.contains("第一行") && screen.contains("你好"),
        "missing multiline CJK input text in screen:\n{screen}"
    );
}

const DUAL_VM_TUI_SCRIPT: &str = r#"
    Rgr::Loop.run do
      state = Rgr::Host.restored_state || { "lines" => [] }
      lines = state["lines"]
      input = +""

      render_now = lambda do
        Rgr::Tui.render({
          type: :vstack,
          children: [
            { type: :paragraph, title: "Boot ##{Rgr::Host.boot_count}", lines: lines, flex: 1 },
            { type: :input, title: "Input", text: input, height: 3 }
          ]
        })
      end

      client = Rgr::Acp::Client.new
      client.on_update do |p|
        u = p["update"]
        if u["sessionUpdate"] == "agent_message_chunk"
          lines << u["content"]["text"]
          render_now.call
        end
      end
      client.start
      render_now.call

      if Rgr::Host.boot_count == 1
        client.initialize_agent
        sid = client.new_session(cwd: ".")["sessionId"]

        Rgr::Tui.each_event do |ev|
          if ev[:kind] == :tui_paste
            input << ev[:text]
          elsif ev[:kind] == :tui_key && ev[:code] == "enter"
            client.prompt(sid, input)
            Rgr::Host.reboot!(state: { lines: lines })
          end
        end
      else
        # Boot #2 receives remaining Ctrl-C key from the SAME TuiSession!
        Rgr::Tui.each_event do |ev|
          break if ev[:kind] == :tui_key && ev[:code] == "c" && ev[:modifiers].include?(:ctrl)
        end
      end

      client.close
    end
"#;

#[test]
fn dual_vm_headless_tui_communicates_over_acp_and_survives_reboot() {
    let (client_ep, agent_ep) = AcpEndpoint::in_process_pair();
    let (session, input_tx) = TuiSession::headless(60, 12);

    // Thread 2: Agent VM (ACP Server)
    let agent_thread = thread::spawn(move || {
        let vm = Vm::new().expect("open agent VM");
        vm.mount(&StdModule::default()).expect("mount StdModule");
        vm.mount(&RtModule).expect("mount RtModule");
        vm.mount(&AcpModule::new(agent_ep))
            .expect("mount AcpModule");
        vm.eval(
            r#"
            Rgr::Loop.run do
              agent = Rgr::Acp::Agent.new
              agent.on_prompt do |params, _cancel|
                sid = params["sessionId"]
                txt = params["prompt"][0]["text"]
                agent.send_text_chunk(sid, "Reply: #{txt}")
                { stopReason: "end_turn" }
              end
              agent.serve
            end
            "#,
        )
        .unwrap_or_else(|e| panic!("agent VM failed:\n{}", e.format_with_backtrace()));
    });

    // Inject synthetic TUI keystrokes for Boot #1:
    // "hi" + Enter -> triggers ACP prompt + live render + TUI hot-reboot!
    let _ = input_tx.send(TuiInput::Paste("hi".to_owned()));
    let _ = input_tx.send(TuiInput::Key {
        code: "enter".to_owned(),
        modifiers: Vec::new(),
    });

    // Thread 1: TUI Supervisor loop (reboots TUI VM once after receiving ACP reply!)
    let tui_bridge = HostBridge::new();

    loop {
        tui_bridge.begin_boot();
        let vm = Vm::new().expect("open tui VM");
        vm.mount(&StdModule::new(tui_bridge.clone()))
            .expect("mount StdModule");
        vm.mount(&RtModule).expect("mount RtModule");
        vm.mount(&AcpModule::new(client_ep.clone()))
            .expect("mount AcpModule");
        vm.mount(&TuiModule::new(session.clone()))
            .expect("mount TuiModule");

        let res = vm.eval(DUAL_VM_TUI_SCRIPT);
        drop(vm);

        if let Some(req) = tui_bridge.take_reboot_request() {
            tui_bridge.set_restored_state(Some(req.state));
            // Deliver Ctrl-C to the freshly booted TUI VM #2 over the SAME TuiSession!
            let _ = input_tx.send(TuiInput::Key {
                code: "c".to_owned(),
                modifiers: vec!["ctrl"],
            });
            continue;
        }
        res.unwrap_or_else(|e| panic!("tui VM failed:\n{}", e.format_with_backtrace()));
        break;
    }

    let screen = session.headless_buffer_lines().join("\n");
    assert!(
        screen.contains("Boot #2"),
        "expected rebooted TUI Boot #2 header:\n{screen}"
    );
    assert!(
        screen.contains("Reply: hi"),
        "expected ACP reply preserved across TUI reboot:\n{screen}"
    );

    client_ep.close();
    agent_thread.join().expect("agent thread exited cleanly");
}

#[test]
fn handles_high_frequency_streaming_without_arena_bloat_or_freeze() {
    let (session, _input) = TuiSession::headless(80, 24);
    let vm = Vm::new().expect("open mruby VM");
    vm.mount(&StdModule::default()).expect("mount StdModule");
    vm.mount(&RtModule).expect("mount RtModule");
    vm.mount(&TuiModule::new(session.clone()))
        .expect("mount TuiModule");

    let start = std::time::Instant::now();
    let out = vm
        .eval(
            r#"
            lines = (0...500).map { |i| [{ text: "line #{i}: ", style: { fg: :dark_gray } }, "payload text #{i}"] }
            30.times do |frame|
              Rgr::Tui.render({
                type: :vstack,
                children: [
                  { type: :paragraph, title: "Stress #{frame}", lines: lines, scroll: 480, wrap: true, flex: 1 },
                  { type: :input, title: "Prompt", text: "ok", height: 3 }
                ]
              })
            end
            "fast"
            "#,
        )
        .unwrap_or_else(|e| panic!("stress render failed:\n{}", e.format_with_backtrace()));

    assert_eq!(out.to_string_lossy().as_deref(), Some("fast"));
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "rendering 30 frames of 500 styled lines took too long: {:?}",
        start.elapsed()
    );
}

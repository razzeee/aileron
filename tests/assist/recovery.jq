def services($state; $status; $outcome):
  .gdm == $state and .status == $status and
  .target == "local system" and .boot_id == .boot and
  .ai_availability == "disabled" and
  (.checks | length == 1) and
  (.checks[0] |
    .name == "services" and .outcome == $outcome and .gaps == [] and
    (.evidence | index("systemctl --system list-units --failed") != null) and
    (.findings | index(if $status == 1 then "Failed: gdm.service"
                       else "No failed system units." end) != null));

length == 3 and
all(.[]; (.boot | test("^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$")) and
         (.entry | length > 0)) and
(map(.boot) | unique | length == 3) and
.[0].entry == .[2].entry and .[1].entry != .[0].entry and
(.[0] | services("active"; 0; "success")) and
(.[1] | services("failed"; 1; "failure")) and
(.[2] | services("active"; 0; "success"))

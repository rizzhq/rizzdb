import "../styles/monitoring.css";
import { render } from "preact";
import { MonitoringApp } from "../views/MonitoringApp";

const mount = document.getElementById("app");
if (mount) {
  render(<MonitoringApp />, mount);
}

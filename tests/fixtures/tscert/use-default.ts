import { renamed as read } from "./bridge";
import directDefault from "./default";
import hidden from "./default";

read();
directDefault();

function sample(hidden: () => number = () => 0) {
    hidden();
}

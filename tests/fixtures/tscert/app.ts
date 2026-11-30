import { forward } from "./barrel";

export const direct = () => 1;
direct();

export class Agent {
    invoke() {}
}

export class Other {
    invoke() {}
}

export function run(Agent: Other) {
    Agent.invoke();
}

forward("value");

class Worker {
    invoke() {}
}
const instance = new Worker();
instance.invoke();

function nested() {
    class Nested {
        invoke() {}
    }
    const nestedInstance = new Nested();
    return nestedInstance.invoke();
}

class Immediate {
    invoke() {}
}
(new Immediate()).invoke();

export function declared() { return 1; }
declared();

function changed() {
    let receiver = new Agent();
    receiver = new Other();
    receiver.invoke();
}

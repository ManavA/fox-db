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

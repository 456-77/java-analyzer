class Main {
    void run(Object task, int count) {
        if (task instanceo/*@full_prefix*/ CheckTask) { }
        if (task ins/*@short_prefix*/ CheckTask) { }
        if (task instanceo/*@no_rhs*/) { }
        if (task != null && task instanceo/*@nested*/ CheckTask) { }
        task.ins/*@member_access*/
        if (count instanceo/*@primitive*/) { }
    }
}

class CheckTask { }
//? complete full_prefix has instanceof
//? complete short_prefix has instanceof
//? complete no_rhs has instanceof
//? complete nested has instanceof
//? complete member_access lacks instanceof
//? complete primitive lacks instanceof
